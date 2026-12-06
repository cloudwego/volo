//! TTHeader streaming framing, compatible with Kitex v0.16.4.
use std::{collections::VecDeque, io::IoSlice, sync::atomic::Ordering};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use linkedbytes::{LinkedBytes, Node};
use tokio::io::{AsyncRead, AsyncReadExt};

use crate::streaming::{IoPhase, Metadata, StreamConfig, StreamError};

pub const MAGIC: u16 = 0x1000;
pub const STREAMING_FLAG: u16 = 0x0002;
pub const FRAME_TYPE_KEY: u16 = 27;
pub const METHOD_KEY: u16 = 9;
pub const THRIFT_STRUCT: u8 = 0x10;
pub const FIXED_HEADER_LEN: usize = 14;
// Use the space already needed by the two owned Bytes in the Raw variant.
const INLINE_FRAME_CAPACITY: usize = std::mem::size_of::<bytes::buf::Chain<Bytes, Bytes>>() - 2;

/// Owned wire segments with a cursor that survives partial writes. Small typed
/// messages stay contiguous; Bytes/FastStr fields retain their original storage.
pub(crate) enum FrameBytes {
    Inline {
        bytes: [u8; INLINE_FRAME_CAPACITY],
        offset: u8,
        len: u8,
    },
    Contiguous(Bytes),
    Raw(bytes::buf::Chain<Bytes, Bytes>),
    Segmented {
        nodes: VecDeque<Node>,
        offset: usize,
        remaining: usize,
    },
}

impl From<Bytes> for FrameBytes {
    fn from(bytes: Bytes) -> Self {
        Self::Contiguous(bytes)
    }
}
impl From<LinkedBytes> for FrameBytes {
    fn from(bytes: LinkedBytes) -> Self {
        match bytes.try_into_bytes_mut() {
            Ok(bytes) => Self::Contiguous(bytes.freeze()),
            Err(bytes) => {
                let remaining = bytes.len();
                // Collect the owned VecDeque iterator without converting/copying
                // its nodes. Only a partial first node needs an offset.
                let mut nodes: VecDeque<_> = bytes.into_iter_list().collect();
                while nodes.front().is_some_and(|node| node.as_ref().is_empty()) {
                    nodes.pop_front();
                }
                Self::Segmented {
                    nodes,
                    offset: 0,
                    remaining,
                }
            }
        }
    }
}
impl FrameBytes {
    pub(crate) fn len(&self) -> usize {
        self.remaining()
    }
    pub(crate) fn is_empty(&self) -> bool {
        !self.has_remaining()
    }
    #[cfg(test)]
    pub(crate) fn into_bytes(mut self) -> Bytes {
        let len = self.remaining();
        self.copy_to_bytes(len)
    }
}
impl Buf for FrameBytes {
    fn remaining(&self) -> usize {
        match self {
            Self::Inline { offset, len, .. } => usize::from(*len - *offset),
            Self::Contiguous(bytes) => bytes.len(),
            Self::Raw(bytes) => bytes.remaining(),
            Self::Segmented { remaining, .. } => *remaining,
        }
    }
    fn chunk(&self) -> &[u8] {
        match self {
            Self::Inline { bytes, offset, len } => &bytes[usize::from(*offset)..usize::from(*len)],
            Self::Contiguous(bytes) => bytes.chunk(),
            Self::Raw(bytes) => bytes.chunk(),
            Self::Segmented { nodes, offset, .. } => {
                nodes.front().map_or(&[], |node| &node.as_ref()[*offset..])
            }
        }
    }
    fn advance(&mut self, mut count: usize) {
        assert!(count <= self.remaining(), "advancing past frame end");
        match self {
            Self::Inline { offset, .. } => *offset += count as u8,
            Self::Contiguous(bytes) => bytes.advance(count),
            Self::Raw(bytes) => bytes.advance(count),
            Self::Segmented {
                nodes,
                offset,
                remaining,
            } => {
                *remaining -= count;
                while let Some(front) = nodes.front() {
                    let available = front.as_ref().len() - *offset;
                    if count < available {
                        *offset += count;
                        break;
                    }
                    count -= available;
                    *offset = 0;
                    nodes.pop_front();
                }
            }
        }
    }
    fn chunks_vectored<'a>(&'a self, dst: &mut [IoSlice<'a>]) -> usize {
        match self {
            Self::Inline { .. } => {
                if dst.is_empty() || !self.has_remaining() {
                    0
                } else {
                    dst[0] = IoSlice::new(self.chunk());
                    1
                }
            }
            Self::Contiguous(bytes) => bytes.chunks_vectored(dst),
            Self::Raw(bytes) => bytes.chunks_vectored(dst),
            Self::Segmented { nodes, offset, .. } => {
                let mut count = 0;
                for (index, node) in nodes.iter().enumerate() {
                    if count == dst.len() {
                        break;
                    }
                    let bytes = &node.as_ref()[if index == 0 { *offset } else { 0 }..];
                    if !bytes.is_empty() {
                        dst[count] = IoSlice::new(bytes);
                        count += 1;
                    }
                }
                count
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameType {
    Meta = 1,
    Header = 2,
    Data = 3,
    Trailer = 4,
    Reset = 5,
}

impl FrameType {
    fn value(self) -> Bytes {
        Bytes::from_static(match self {
            Self::Meta => b"1",
            Self::Header => b"2",
            Self::Data => b"3",
            Self::Trailer => b"4",
            Self::Reset => b"5",
        })
    }

    fn parse(value: &[u8]) -> Result<Self, StreamError> {
        match value {
            b"1" => Ok(Self::Meta),
            b"2" => Ok(Self::Header),
            b"3" => Ok(Self::Data),
            b"4" => Ok(Self::Trailer),
            b"5" => Ok(Self::Reset),
            _ => Err(protocol("unknown frame type")),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Frame {
    pub stream_id: i32,
    pub kind: FrameType,
    pub method: Bytes,
    pub metadata: Metadata,
    pub payload: Bytes,
}

impl Frame {
    pub fn new(stream_id: i32, kind: FrameType, method: Bytes, payload: Bytes) -> Self {
        Self {
            stream_id,
            kind,
            method,
            metadata: Metadata::default(),
            payload,
        }
    }

    pub fn encode(&self, config: &StreamConfig) -> Result<Bytes, StreamError> {
        Self::encode_parts(
            self.stream_id,
            self.kind,
            &self.method,
            &self.metadata,
            &self.payload,
            config,
        )
    }

    pub(crate) fn encode_parts(
        stream_id: i32,
        kind: FrameType,
        method: &[u8],
        metadata: &Metadata,
        payload: &[u8],
        config: &StreamConfig,
    ) -> Result<Bytes, StreamError> {
        Self::encode_fields(
            stream_id,
            HeaderFields {
                metadata,
                frame: Some((kind, method)),
                service: None,
            },
            payload,
            config,
        )
    }

    pub(crate) fn encode_request_header(
        stream_id: i32,
        method: &[u8],
        service: &[u8],
        metadata: &Metadata,
        config: &StreamConfig,
    ) -> Result<FrameBytes, StreamError> {
        Self::encode_queued_fields(
            stream_id,
            HeaderFields {
                metadata,
                frame: Some((FrameType::Header, method)),
                service: Some(service),
            },
            &[],
            config,
        )
    }

    pub(crate) fn encode_queued(&self, config: &StreamConfig) -> Result<FrameBytes, StreamError> {
        Self::encode_queued_parts(
            self.stream_id,
            self.kind,
            &self.method,
            &self.metadata,
            &self.payload,
            config,
        )
    }

    pub(crate) fn encode_queued_parts(
        stream_id: i32,
        kind: FrameType,
        method: &[u8],
        metadata: &Metadata,
        payload: &[u8],
        config: &StreamConfig,
    ) -> Result<FrameBytes, StreamError> {
        Self::encode_queued_fields(
            stream_id,
            HeaderFields {
                metadata,
                frame: Some((kind, method)),
                service: None,
            },
            payload,
            config,
        )
    }

    fn encode_queued_fields(
        stream_id: i32,
        fields: HeaderFields<'_>,
        payload: &[u8],
        config: &StreamConfig,
    ) -> Result<FrameBytes, StreamError> {
        let header_len = fields.encoded_len(config)?;
        let len = frame_len(header_len, payload.len(), config)?;
        if len <= INLINE_FRAME_CAPACITY {
            let mut bytes = [0; INLINE_FRAME_CAPACITY];
            let mut output = &mut bytes[..len];
            write_fixed_header(stream_id, len, header_len, &mut output);
            fields.write(&mut output)?;
            output.put_slice(payload);
            Ok(FrameBytes::Inline {
                bytes,
                offset: 0,
                len: len as u8,
            })
        } else {
            let mut output = BytesMut::with_capacity(len);
            write_fixed_header(stream_id, len, header_len, &mut output);
            fields.write(&mut output)?;
            output.extend_from_slice(payload);
            Ok(FrameBytes::Contiguous(output.freeze()))
        }
    }

    fn encode_fields(
        stream_id: i32,
        fields: HeaderFields<'_>,
        payload: &[u8],
        config: &StreamConfig,
    ) -> Result<Bytes, StreamError> {
        let header_len = fields.encoded_len(config)?;
        let len = frame_len(header_len, payload.len(), config)?;
        let mut output = BytesMut::with_capacity(len);
        write_fixed_header(stream_id, len, header_len, &mut output);
        fields.write(&mut output)?;
        output.extend_from_slice(payload);
        Ok(output.freeze())
    }

    pub fn decode(bytes: Bytes, config: &StreamConfig) -> Result<Self, StreamError> {
        Self::decode_inner(bytes, config, false)
    }

    fn decode_inner(
        mut bytes: Bytes,
        config: &StreamConfig,
        compact_header: bool,
    ) -> Result<Self, StreamError> {
        if bytes.len() < FIXED_HEADER_LEN {
            return Err(protocol("truncated fixed header"));
        }
        let total = bytes.get_u32() as usize;
        if total != bytes.len() || total + 4 > config.max_frame_bytes {
            return Err(protocol("invalid frame length"));
        }
        if bytes.get_u16() != MAGIC || bytes.get_u16() & STREAMING_FLAG == 0 {
            return Err(protocol("connection switched away from TTStream"));
        }
        let stream_id = bytes.get_i32();
        let header_len = usize::from(bytes.get_u16()) * 4;
        if header_len < 2 || header_len > config.max_header_bytes || header_len > bytes.len() {
            return Err(protocol("invalid header length"));
        }
        let header = bytes.split_to(header_len);
        let mut header = if compact_header {
            header
        } else {
            Bytes::copy_from_slice(&header)
        };
        let protocol_id = header.get_u8();
        if !matches!(protocol_id, 0 | 3 | 4 | THRIFT_STRUCT | 0x11) {
            return Err(protocol("unknown protocol id"));
        }
        let transforms = usize::from(header.get_u8());
        take(&mut header, transforms)?;
        let mut metadata = Metadata::default();
        let mut entries = 0usize;
        while header.has_remaining() {
            match header.get_u8() {
                0 => {}
                1 => {
                    let count = number(&mut header)?;
                    entries += count;
                    if entries > config.max_metadata_entries {
                        return Err(protocol("metadata entry limit exceeded"));
                    }
                    for _ in 0..count {
                        let key = string(&mut header)?;
                        let value = string(&mut header)?;
                        metadata.string.insert(key, value);
                    }
                }
                0x10 => {
                    let count = number(&mut header)?;
                    entries += count;
                    if entries > config.max_metadata_entries {
                        return Err(protocol("metadata entry limit exceeded"));
                    }
                    for _ in 0..count {
                        let key = number(&mut header)? as u16;
                        let value = string(&mut header)?;
                        metadata.int.insert(key, value);
                    }
                }
                0x11 => {
                    entries += 1;
                    if entries > config.max_metadata_entries {
                        return Err(protocol("metadata entry limit exceeded"));
                    }
                    metadata.insert(
                        Bytes::from_static(b"RPC_TRANSIT_gdpr-token"),
                        string(&mut header)?,
                    );
                }
                _ => return Err(protocol("unknown header info id")),
            }
        }
        let kind = FrameType::parse(
            metadata
                .int
                .get(&FRAME_TYPE_KEY)
                .ok_or_else(|| protocol("missing frame type"))?,
        )?;
        let method = metadata.int.get(&METHOD_KEY).cloned().unwrap_or_default();
        Ok(Self {
            stream_id,
            kind,
            method,
            metadata,
            payload: Bytes::copy_from_slice(&bytes),
        })
    }
}

// Protocol fields override user metadata without cloning or mutating its trees.
// Both the direct frame encoder and reusable DATA templates use the same order.
struct HeaderFields<'a> {
    metadata: &'a Metadata,
    frame: Option<(FrameType, &'a [u8])>,
    service: Option<&'a [u8]>,
}

impl HeaderFields<'_> {
    fn string_len(&self) -> usize {
        self.metadata.string.len()
            + usize::from(
                self.service.is_some() && !self.metadata.string.contains_key(b"isn".as_slice()),
            )
    }

    fn for_each_string(
        &self,
        mut visit: impl FnMut(&[u8], &[u8]) -> Result<(), StreamError>,
    ) -> Result<(), StreamError> {
        let mut entries = self.metadata.string.iter().peekable();
        if let Some(service) = self.service {
            let key = b"isn".as_slice();
            while let Some((key, value)) = entries.next_if(|entry| entry.0.as_ref() < key) {
                visit(key, value)?;
            }
            entries.next_if(|entry| entry.0.as_ref() == key);
            visit(key, service)?;
        }
        for (key, value) in entries {
            visit(key, value)?;
        }
        Ok(())
    }

    fn int_len(&self) -> usize {
        self.metadata.int.len()
            + if self.frame.is_some() {
                usize::from(!self.metadata.int.contains_key(&METHOD_KEY))
                    + usize::from(!self.metadata.int.contains_key(&FRAME_TYPE_KEY))
            } else {
                0
            }
    }

    fn for_each_int(
        &self,
        mut visit: impl FnMut(u16, &[u8]) -> Result<(), StreamError>,
    ) -> Result<(), StreamError> {
        let mut entries = self.metadata.int.iter().peekable();
        if let Some((kind, method)) = self.frame {
            let kind = kind.value();
            for (key, value) in [(METHOD_KEY, method), (FRAME_TYPE_KEY, kind.as_ref())] {
                while let Some((&key, value)) = entries.next_if(|entry| *entry.0 < key) {
                    visit(key, value)?;
                }
                entries.next_if(|entry| *entry.0 == key);
                visit(key, value)?;
            }
        }
        for (&key, value) in entries {
            visit(key, value)?;
        }
        Ok(())
    }

    fn encoded_len(&self, config: &StreamConfig) -> Result<usize, StreamError> {
        let int_len = self.int_len();
        let string_len = self.string_len();
        if int_len + string_len > config.max_metadata_entries {
            return Err(protocol("metadata entry limit exceeded"));
        }
        let mut len = 2usize;
        for count in [string_len, int_len] {
            u16::try_from(count).map_err(|_| protocol("header value too large"))?;
            if count != 0 {
                len += 3;
            }
        }
        let mut add_string = |value: &[u8]| -> Result<(), StreamError> {
            u16::try_from(value.len()).map_err(|_| protocol("header value too large"))?;
            len = len
                .checked_add(2 + value.len())
                .ok_or_else(|| protocol("header too large"))?;
            Ok(())
        };
        self.for_each_string(|key, value| {
            add_string(key)?;
            add_string(value)
        })?;
        self.for_each_int(|_, value| add_string(value))?;
        len = len
            .checked_add(2 * int_len)
            .and_then(|len| len.checked_add(3))
            .map(|len| len & !3)
            .ok_or_else(|| protocol("header too large"))?;
        if len > config.max_header_bytes || len / 4 > u16::MAX as usize {
            return Err(protocol("header too large"));
        }
        Ok(len)
    }

    fn write(&self, output: &mut impl BufMut) -> Result<(), StreamError> {
        let start = output.remaining_mut();
        output.put_u8(THRIFT_STRUCT);
        output.put_u8(0);
        let string_len = self.string_len();
        if string_len != 0 {
            output.put_u8(1);
            put_number(output, string_len)?;
            self.for_each_string(|key, value| {
                put_string(output, key)?;
                put_string(output, value)
            })?;
        }
        let int_len = self.int_len();
        if int_len != 0 {
            output.put_u8(0x10);
            put_number(output, int_len)?;
            self.for_each_int(|key, value| {
                output.put_u16(key);
                put_string(output, value)
            })?;
        }
        while !(start - output.remaining_mut()).is_multiple_of(4) {
            output.put_u8(0);
        }
        Ok(())
    }
}

fn frame_len(
    header_len: usize,
    payload_len: usize,
    config: &StreamConfig,
) -> Result<usize, StreamError> {
    let len = FIXED_HEADER_LEN
        .checked_add(header_len)
        .and_then(|n| n.checked_add(payload_len))
        .ok_or_else(|| protocol("frame length overflow"))?;
    if len > config.max_frame_bytes || len - 4 > u32::MAX as usize {
        return Err(protocol("frame too large"));
    }
    Ok(len)
}

fn write_fixed_header(stream_id: i32, len: usize, header_len: usize, output: &mut impl BufMut) {
    output.put_u32((len - 4) as u32);
    output.put_u16(MAGIC);
    output.put_u16(STREAMING_FLAG);
    output.put_i32(stream_id);
    output.put_u16((header_len / 4) as u16);
}

/// Reusable immutable header: DATA sends fill only length and signed stream id.
#[derive(Clone, Debug)]
pub struct FrameTemplate {
    header: TemplateHeader,
}

#[derive(Clone, Debug)]
enum TemplateHeader {
    Inline { bytes: [u8; 32], len: u8 },
    Heap(Bytes),
}

impl AsRef<[u8]> for TemplateHeader {
    fn as_ref(&self) -> &[u8] {
        match self {
            Self::Inline { bytes, len } => &bytes[..usize::from(*len)],
            Self::Heap(bytes) => bytes,
        }
    }
}

impl FrameTemplate {
    pub fn data(method: Bytes, config: &StreamConfig) -> Result<Self, StreamError> {
        Self::data_borrowed(&method, config)
    }

    pub(crate) fn data_borrowed(method: &[u8], config: &StreamConfig) -> Result<Self, StreamError> {
        Self::from_fields(
            HeaderFields {
                metadata: &Metadata::default(),
                frame: Some((FrameType::Data, method)),
                service: None,
            },
            config,
        )
    }

    pub fn new(metadata: &Metadata, config: &StreamConfig) -> Result<Self, StreamError> {
        Self::from_fields(
            HeaderFields {
                metadata,
                frame: None,
                service: None,
            },
            config,
        )
    }

    fn from_fields(fields: HeaderFields<'_>, config: &StreamConfig) -> Result<Self, StreamError> {
        let len = fields.encoded_len(config)?;
        let header = if len <= 32 {
            let mut bytes = [0; 32];
            fields.write(&mut &mut bytes[..len])?;
            TemplateHeader::Inline {
                bytes,
                len: len as u8,
            }
        } else {
            let mut bytes = BytesMut::with_capacity(len);
            fields.write(&mut bytes)?;
            TemplateHeader::Heap(bytes.freeze())
        };
        Ok(Self { header })
    }

    pub(crate) fn payload_limit(&self, config: &StreamConfig) -> usize {
        config
            .max_frame_bytes
            .saturating_sub(FIXED_HEADER_LEN + self.header.as_ref().len())
    }
    pub fn encode(
        &self,
        stream_id: i32,
        payload: &[u8],
        config: &StreamConfig,
    ) -> Result<Bytes, StreamError> {
        self.encode_with(stream_id, payload.len(), config, |output| {
            output.extend_from_slice(payload);
            Ok(())
        })
    }

    pub(crate) fn encode_with(
        &self,
        stream_id: i32,
        payload_len: usize,
        config: &StreamConfig,
        encode: impl FnOnce(&mut BytesMut) -> Result<(), StreamError>,
    ) -> Result<Bytes, StreamError> {
        let len = self.frame_len(payload_len, config)?;
        let mut output = BytesMut::with_capacity(len);
        self.write_header(stream_id, len, &mut output);
        encode(&mut output)?;
        if output.len() != len {
            return Err(protocol("encoded size disagrees with reserved length"));
        }
        Ok(output.freeze())
    }

    pub(crate) fn encode_linked(
        &self,
        stream_id: i32,
        payload_len: usize,
        zero_copy_len: usize,
        config: &StreamConfig,
        encode: impl FnOnce(&mut LinkedBytes) -> Result<(), StreamError>,
    ) -> Result<FrameBytes, StreamError> {
        let len = self.frame_len(payload_len, config)?;
        let mut output = LinkedBytes::with_capacity(len - zero_copy_len.min(payload_len));
        self.write_header(stream_id, len, &mut output);
        encode(&mut output)?;
        if output.len() != len {
            return Err(protocol("encoded size disagrees with reserved length"));
        }
        Ok(output.into())
    }

    pub(crate) fn encode_bytes(
        &self,
        stream_id: i32,
        payload: Bytes,
        config: &StreamConfig,
    ) -> Result<FrameBytes, StreamError> {
        let len = self.frame_len(payload.len(), config)?;
        let mut header = BytesMut::with_capacity(len - payload.len());
        self.write_header(stream_id, len, &mut header);
        // Raw sends need only two segments, without allocating a node list.
        Ok(FrameBytes::Raw(header.freeze().chain(payload)))
    }

    fn frame_len(&self, payload_len: usize, config: &StreamConfig) -> Result<usize, StreamError> {
        frame_len(self.header.as_ref().len(), payload_len, config)
    }

    fn write_header(&self, stream_id: i32, len: usize, output: &mut impl BufMut) {
        let header = self.header.as_ref();
        write_fixed_header(stream_id, len, header.len(), output);
        output.put_slice(header);
    }
}

pub fn matches_prefix(bytes: &[u8]) -> bool {
    bytes.len() >= 8
        && bytes[4..6] == MAGIC.to_be_bytes()
        && u16::from_be_bytes([bytes[6], bytes[7]]) & STREAMING_FLAG != 0
}

pub async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    config: &StreamConfig,
) -> Result<Option<Frame>, StreamError> {
    let mut header = BytesMut::new();
    match read_frame_admitted(reader, config, &mut header, None, false, |_, _| Some(())).await? {
        Some(FrameRead::Frame(frame, ())) => Ok(Some(frame)),
        Some(FrameRead::Protocol(..) | FrameRead::Request(..)) => {
            unreachable!("public reader decodes all metadata")
        }
        None => Ok(None),
        Some(FrameRead::Discarded) => unreachable!("unconditional admission"),
    }
}

pub(crate) enum FrameRead<T> {
    Frame(Frame, T),
    Protocol(Frame, T, ProtocolMetadata),
    Request(Frame, T, std::sync::Arc<RequestMetadata>),
    Discarded,
}

/// The complete metadata of a header containing only the two protocol fields.
/// Keep absence of METHOD distinct from an explicitly empty value.
#[derive(Clone, Debug)]
pub(crate) struct ProtocolMetadata {
    kind: FrameType,
    method: Option<ProtocolMethod>,
}

// A Bytes owner is 32 bytes. Keep short binary names within that payload size
// instead of allocating a tiny buffer for each received HEADER and TRAILER.
// Larger names retain the existing independent Bytes allocation.
#[derive(Clone, Debug)]
enum ProtocolMethod {
    Inline { bytes: [u8; 31], len: u8 },
    Heap(Bytes),
}

impl ProtocolMethod {
    fn copy_from_slice(value: &[u8]) -> Self {
        if value.len() <= 31 {
            let mut bytes = [0; 31];
            bytes[..value.len()].copy_from_slice(value);
            Self::Inline {
                bytes,
                len: value.len() as u8,
            }
        } else {
            Self::Heap(Bytes::copy_from_slice(value))
        }
    }

    fn snapshot(&self) -> Bytes {
        match self {
            Self::Inline { bytes, len } => Bytes::copy_from_slice(&bytes[..usize::from(*len)]),
            Self::Heap(bytes) => bytes.clone(),
        }
    }

    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Inline { bytes, len } => &bytes[..usize::from(*len)],
            Self::Heap(bytes) => bytes,
        }
    }
}

/// The common request HEADER is complete without constructing either metadata
/// tree. Routing borrows these owned fields; public metadata is materialized
/// once, only when requested, and remains an immutable wire snapshot.
#[derive(Debug)]
pub(crate) struct RequestMetadata {
    method: Option<ProtocolMethod>,
    service: ProtocolMethod,
    decoded: std::sync::OnceLock<Metadata>,
}

impl RequestMetadata {
    fn new(method: Option<&[u8]>, service: &[u8]) -> Self {
        Self {
            method: method.map(ProtocolMethod::copy_from_slice),
            service: ProtocolMethod::copy_from_slice(service),
            decoded: std::sync::OnceLock::new(),
        }
    }

    pub(crate) fn method(&self) -> &[u8] {
        self.method.as_ref().map_or(&[], ProtocolMethod::as_bytes)
    }

    pub(crate) fn service(&self) -> &[u8] {
        self.service.as_bytes()
    }

    pub(crate) fn metadata(&self) -> &Metadata {
        self.decoded.get_or_init(|| {
            let mut metadata = Metadata::default();
            metadata
                .int
                .insert(FRAME_TYPE_KEY, FrameType::Header.value());
            if let Some(method) = &self.method {
                metadata.int.insert(METHOD_KEY, method.snapshot());
            }
            metadata.insert(Bytes::from_static(b"isn"), self.service.snapshot());
            metadata
        })
    }
}

impl ProtocolMetadata {
    pub(crate) fn snapshot(&self) -> Metadata {
        let mut metadata = Metadata::default();
        metadata.int.insert(FRAME_TYPE_KEY, self.kind.value());
        if let Some(method) = &self.method {
            metadata.int.insert(METHOD_KEY, method.snapshot());
        }
        metadata
    }
}

/// Keep a few independent DATA allocations on the connection's reader task.
/// An empty tail shares ownership with the delivered payload, so `try_reclaim`
/// can rewind it only after every application-held view has been released.
/// Large payloads use exact sizes. Small payloads share disjoint ranges of an
/// 8 KiB slab; the unused tail is writable without touching delivered ranges.
pub(crate) struct PayloadCache {
    slots: [Option<CachedPayload>; 4],
    small: Option<CachedPayload>,
    retired_small: [Option<CachedPayload>; 3],
    small_capacity: usize,
    next: usize,
    max_payload: usize,
    shared_limit: usize,
}

// Queued bytes and cache storage have separate budgets: inability to retain a
// buffer must not reject an otherwise admissible frame. This counter bounds
// cached storage across connections, including buffers currently being filled.
static CACHED_PAYLOAD_BYTES: crate::streaming::resources::SharedByteCounter =
    crate::streaming::resources::SharedByteCounter::new();

struct CacheReservation(usize);

impl Drop for CacheReservation {
    fn drop(&mut self) {
        CACHED_PAYLOAD_BYTES.fetch_sub(self.0, Ordering::Relaxed);
    }
}

struct CachedPayload {
    bytes: BytesMut,
    reservation: Option<CacheReservation>,
}

impl PayloadCache {
    pub(crate) fn new(config: &StreamConfig) -> Self {
        let small_capacity = (8 * 1024)
            .min(config.max_frame_bytes)
            .min(config.recv_bytes)
            .min(config.connection_recv_bytes / 8)
            .min(config.shared_recv_bytes / 8);
        Self {
            slots: std::array::from_fn(|_| None),
            small: None,
            retired_small: std::array::from_fn(|_| None),
            small_capacity,
            next: 0,
            // No eager allocation. Bound the four retained DATA buffers by
            // configured wire and receive budgets, including the small slabs.
            // A business payload size is not its encoded wire size.
            max_payload: config
                .max_frame_bytes
                .min(config.recv_bytes)
                .min(
                    config
                        .connection_recv_bytes
                        .saturating_sub(small_capacity * 4)
                        / 4,
                )
                .min(config.shared_recv_bytes / 4),
            shared_limit: config.shared_recv_bytes,
        }
    }

    fn accepts(&self, len: usize) -> bool {
        self.is_small(len) || (len >= 8 * 1024 && len <= self.max_payload)
    }

    fn is_small(&self, len: usize) -> bool {
        len != 0 && len < 8 * 1024 && len <= self.small_capacity
    }

    fn take(&mut self, len: usize) -> CachedPayload {
        if self.is_small(len) {
            let mut previous = self.small.take();
            if let Some(payload) = &mut previous
                && (payload.bytes.capacity() >= len || payload.bytes.try_reclaim(len))
            {
                return previous.unwrap();
            }
            for slot in &mut self.retired_small {
                if slot
                    .as_mut()
                    .is_some_and(|payload| payload.bytes.try_reclaim(len))
                {
                    let available = slot.take().unwrap();
                    *slot = previous;
                    return available;
                }
            }
            if previous.is_some() {
                if let Some(slot) = self.retired_small.iter_mut().find(|slot| slot.is_none()) {
                    *slot = previous.take();
                } else {
                    // Keep charging every retained slab, including one pinned
                    // by a tiny queued payload. Four held slabs never grow a
                    // fifth; normal exact-sized payload allocation remains valid.
                    self.small = previous;
                    return CachedPayload {
                        bytes: BytesMut::with_capacity(len),
                        reservation: None,
                    };
                }
            }
            let reservation = crate::streaming::resources::reserve_bytes(
                &CACHED_PAYLOAD_BYTES,
                self.small_capacity,
                self.shared_limit,
            )
            .ok()
            .map(|_| CacheReservation(self.small_capacity));
            return CachedPayload {
                bytes: BytesMut::with_capacity(if reservation.is_some() {
                    self.small_capacity
                } else {
                    len
                }),
                reservation,
            };
        }
        let mut empty = None;
        let mut replacement = None;
        for offset in 0..self.slots.len() {
            let index = (self.next + offset) % self.slots.len();
            match &mut self.slots[index] {
                Some(payload) if payload.reservation.as_ref().unwrap().0 == len => {
                    if payload.bytes.try_reclaim(len) {
                        self.next = index;
                        return self.slots[index].take().unwrap();
                    }
                }
                None => {
                    empty.get_or_insert(index);
                }
                Some(_) => {
                    replacement.get_or_insert(index);
                }
            }
        }
        let reservation = empty.or(replacement).and_then(|index| {
            self.next = index;
            // An evicted buffer can still be owned by the application. The
            // reader no longer retains it, so it no longer charges the cache.
            self.slots[index] = None;
            crate::streaming::resources::reserve_bytes(
                &CACHED_PAYLOAD_BYTES,
                len,
                self.shared_limit,
            )
            .ok()
            .map(|_| CacheReservation(len))
        });
        // If every matching slot is still held by the application, use the
        // ordinary allocation/freeze path without promoting another cache entry.
        CachedPayload {
            bytes: BytesMut::with_capacity(len),
            reservation,
        }
    }

    fn freeze(&mut self, mut payload: CachedPayload) -> Bytes {
        if payload.reservation.is_none() {
            return payload.bytes.freeze();
        }
        let small = self.is_small(payload.bytes.len());
        let bytes = payload.bytes.split().freeze();
        if small {
            self.small = Some(payload);
        } else {
            self.slots[self.next] = Some(payload);
        }
        bytes
    }
}

/// Decode only the bounded header before reserving payload memory. Rejected,
/// otherwise well-formed payloads are drained through an 8 KiB scratch buffer.
pub(crate) async fn read_frame_admitted<R: AsyncRead + Unpin, T>(
    reader: &mut R,
    config: &StreamConfig,
    header: &mut BytesMut,
    payload_cache: Option<&mut PayloadCache>,
    skip_data_metadata: bool,
    admit: impl FnOnce(&Frame, usize) -> Option<T>,
) -> Result<Option<FrameRead<T>>, StreamError> {
    // A complete buffered fixed header needs one read. Keep clean EOF distinct
    // from a truncated header without splitting every read into 1 + 13 bytes.
    let mut fixed = [0u8; FIXED_HEADER_LEN];
    let mut filled = 0;
    while filled < fixed.len() {
        let read = reader
            .read(&mut fixed[filled..])
            .await
            .map_err(|e| StreamError::transport(e, IoPhase::Read, true))?;
        if read == 0 {
            if filled == 0 {
                return Ok(None);
            }
            return Err(StreamError::transport(
                std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "early eof"),
                IoPhase::Read,
                true,
            ));
        }
        filled += read;
    }
    let len = u32::from_be_bytes(fixed[..4].try_into().expect("fixed length")) as usize;
    if len < FIXED_HEADER_LEN - 4
        || len
            .checked_add(4)
            .is_none_or(|n| n > config.max_frame_bytes)
    {
        return Err(protocol("invalid frame length"));
    }
    if !matches_prefix(&fixed) {
        return Err(protocol("connection switched away from TTStream"));
    }
    let header_len = usize::from(u16::from_be_bytes([fixed[12], fixed[13]])) * 4;
    if header_len < 2
        || header_len > config.max_header_bytes
        || header_len > len - (FIXED_HEADER_LEN - 4)
    {
        return Err(protocol("invalid header length"));
    }
    let payload_len = len - (FIXED_HEADER_LEN - 4) - header_len;
    header.clear();
    header.reserve(FIXED_HEADER_LEN + header_len);
    fixed[..4].copy_from_slice(&((FIXED_HEADER_LEN - 4 + header_len) as u32).to_be_bytes());
    header.extend_from_slice(&fixed);
    let mut limited = (&mut *reader).take(header_len as u64);
    while header.len() < FIXED_HEADER_LEN + header_len {
        if limited
            .read_buf(header)
            .await
            .map_err(|e| StreamError::transport(e, IoPhase::Read, true))?
            == 0
        {
            return Err(protocol("truncated TTStream header"));
        }
    }
    let plain = if skip_data_metadata {
        protocol_header(&header[FIXED_HEADER_LEN..], config)?
    } else {
        None
    };
    let mut protocol = None;
    let mut request = None;
    let mut frame = if let Some(ProtocolHeader {
        kind,
        method,
        service,
    }) = plain
    {
        if let Some(service) = service {
            debug_assert_eq!(kind, FrameType::Header);
            request = Some(std::sync::Arc::new(RequestMetadata::new(method, service)));
        } else if kind != FrameType::Data {
            protocol = Some(ProtocolMetadata {
                kind,
                method: method.map(ProtocolMethod::copy_from_slice),
            });
        }
        Frame::new(
            i32::from_be_bytes(fixed[8..12].try_into().expect("stream id")),
            kind,
            Bytes::new(),
            Bytes::new(),
        )
    } else {
        // Only control/metadata frames retain header storage. DATA reuses it.
        Frame::decode_inner(Bytes::copy_from_slice(header), config, true)?
    };
    let Some(reservation) = admit(&frame, payload_len) else {
        let mut remaining = payload_len;
        let mut scratch = [0u8; 8192];
        while remaining != 0 {
            let len = remaining.min(scratch.len());
            reader
                .read_exact(&mut scratch[..len])
                .await
                .map_err(|e| StreamError::transport(e, IoPhase::Read, true))?;
            remaining -= len;
        }
        return Ok(Some(FrameRead::Discarded));
    };
    // Admission precedes either allocation or reuse. Retained application Bytes
    // never become mutable; small payloads own disjoint immutable slab ranges.
    let mut payload_cache =
        payload_cache.filter(|cache| frame.kind == FrameType::Data && cache.accepts(payload_len));
    let mut payload = match payload_cache.as_mut() {
        Some(cache) => cache.take(payload_len),
        None => CachedPayload {
            bytes: BytesMut::with_capacity(payload_len),
            reservation: None,
        },
    };
    let mut limited = reader.take(payload_len as u64);
    while payload.bytes.len() < payload_len {
        if limited
            .read_buf(&mut payload.bytes)
            .await
            .map_err(|e| StreamError::transport(e, IoPhase::Read, true))?
            == 0
        {
            return Err(StreamError::transport(
                std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "truncated TTStream payload",
                ),
                IoPhase::Read,
                true,
            ));
        }
    }
    frame.payload = match payload_cache {
        Some(cache) => cache.freeze(payload),
        None => payload.bytes.freeze(),
    };
    if let Some(request) = request {
        return Ok(Some(FrameRead::Request(frame, reservation, request)));
    }
    Ok(Some(match protocol {
        Some(protocol) => FrameRead::Protocol(frame, reservation, protocol),
        None => FrameRead::Frame(frame, reservation),
    }))
}

struct ProtocolHeader<'a> {
    kind: FrameType,
    method: Option<&'a [u8]>,
    service: Option<&'a [u8]>,
}

/// Validate headers containing only protocol fields. Application metadata and
/// unusual encodings retain the full decoder and its original validation.
fn protocol_header<'a>(
    mut header: &'a [u8],
    config: &StreamConfig,
) -> Result<Option<ProtocolHeader<'a>>, StreamError> {
    if header.len() < 2 || !matches!(header[0], 0 | 3 | 4 | THRIFT_STRUCT | 0x11) {
        return Ok(None);
    }
    let transforms = usize::from(header[1]);
    header = match header.get(2 + transforms..) {
        Some(header) => header,
        None => return Ok(None),
    };
    let mut entries = 0usize;
    let mut kind = None;
    let mut method = None;
    let mut service = None;
    while let Some((&info, rest)) = header.split_first() {
        header = rest;
        match info {
            0 => {}
            1 => {
                if header.len() < 2 {
                    return Ok(None);
                }
                let count = usize::from(header.get_u16());
                entries += count;
                if entries > config.max_metadata_entries {
                    return Err(protocol("metadata entry limit exceeded"));
                }
                for _ in 0..count {
                    if header.len() < 2 {
                        return Ok(None);
                    }
                    let len = usize::from(header.get_u16());
                    if len > header.len() {
                        return Ok(None);
                    }
                    let (key, rest) = header.split_at(len);
                    header = rest;
                    if key != b"isn" || header.len() < 2 {
                        return Ok(None);
                    }
                    let len = usize::from(header.get_u16());
                    if len > header.len() {
                        return Ok(None);
                    }
                    let (value, rest) = header.split_at(len);
                    header = rest;
                    service = Some(value);
                }
            }
            0x10 => {
                if header.len() < 2 {
                    return Ok(None);
                }
                let count = usize::from(header.get_u16());
                entries += count;
                if entries > config.max_metadata_entries {
                    return Err(protocol("metadata entry limit exceeded"));
                }
                for _ in 0..count {
                    if header.len() < 4 {
                        return Ok(None);
                    }
                    let key = header.get_u16();
                    let len = usize::from(header.get_u16());
                    if len > header.len() {
                        return Ok(None);
                    }
                    let (value, rest) = header.split_at(len);
                    header = rest;
                    match key {
                        FRAME_TYPE_KEY => kind = Some(value),
                        METHOD_KEY => method = Some(value),
                        _ => return Ok(None),
                    }
                }
            }
            _ => return Ok(None),
        }
    }
    // Only HEADER may defer the service field; all other application-bearing
    // frame kinds retain the complete parser and their existing metadata path.
    if service.is_some() && kind != Some(b"2".as_slice()) {
        return Ok(None);
    }
    Ok(match kind {
        Some(b"2") => Some(ProtocolHeader {
            kind: FrameType::Header,
            method,
            service,
        }),
        Some(b"3") => Some(ProtocolHeader {
            kind: FrameType::Data,
            method,
            service,
        }),
        Some(b"4") => Some(ProtocolHeader {
            kind: FrameType::Trailer,
            method,
            service,
        }),
        _ => None,
    })
}

#[cfg(test)]
fn plain_data_header(header: &[u8], config: &StreamConfig) -> Result<bool, StreamError> {
    Ok(protocol_header(header, config)?.is_some_and(|header| header.kind == FrameType::Data))
}

fn protocol(message: &str) -> StreamError {
    StreamError::Protocol(message.into())
}
fn number(bytes: &mut Bytes) -> Result<usize, StreamError> {
    if bytes.len() < 2 {
        return Err(protocol("truncated header number"));
    }
    Ok(usize::from(bytes.get_u16()))
}
fn take(bytes: &mut Bytes, len: usize) -> Result<Bytes, StreamError> {
    if len > bytes.len() {
        return Err(protocol("truncated header value"));
    }
    Ok(bytes.split_to(len))
}
fn string(bytes: &mut Bytes) -> Result<Bytes, StreamError> {
    let len = number(bytes)?;
    take(bytes, len)
}
fn put_number(bytes: &mut impl BufMut, len: usize) -> Result<(), StreamError> {
    bytes.put_u16(u16::try_from(len).map_err(|_| protocol("header value too large"))?);
    Ok(())
}
fn put_string(bytes: &mut impl BufMut, value: &[u8]) -> Result<(), StreamError> {
    put_number(bytes, value.len())?;
    bytes.put_slice(value);
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    #[tokio::test]
    async fn fixed_header_eof_and_fragmentation_preserve_frame_boundaries() {
        use std::{
            pin::Pin,
            task::{Context, Poll},
        };

        use tokio::io::ReadBuf;

        struct Fragmented<'a> {
            input: &'a [u8],
            pending: bool,
        }
        impl AsyncRead for Fragmented<'_> {
            fn poll_read(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                output: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                let this = self.get_mut();
                if this.pending {
                    this.pending = false;
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                if !this.input.is_empty() && output.remaining() != 0 {
                    output.put_slice(&this.input[..1]);
                    this.input = &this.input[1..];
                    this.pending = true;
                }
                Poll::Ready(Ok(()))
            }
        }

        let config = StreamConfig::default();
        let frame = Frame::new(
            7,
            FrameType::Data,
            Bytes::from_static(b"M"),
            Bytes::from_static(b"payload"),
        );
        let wire = frame.encode(&config).unwrap();
        for len in 0..FIXED_HEADER_LEN {
            let mut input = &wire[..len];
            let result = read_frame(&mut input, &config).await;
            if len == 0 {
                assert!(result.unwrap().is_none());
            } else {
                let StreamError::Transport {
                    source,
                    phase,
                    committed,
                } = result.unwrap_err()
                else {
                    panic!("partial fixed header must retain transport EOF");
                };
                assert_eq!(source.kind(), std::io::ErrorKind::UnexpectedEof);
                assert_eq!(source.to_string(), "early eof");
                assert_eq!(phase, IoPhase::Read);
                assert!(committed);
            }
        }
        let expected = Frame::decode(wire.clone(), &config).unwrap();
        let joined = [wire.as_ref(), wire.as_ref()].concat();
        let mut input = Fragmented {
            input: &joined,
            pending: false,
        };
        for _ in 0..2 {
            assert_eq!(
                read_frame(&mut input, &config).await.unwrap().unwrap(),
                expected
            );
        }
        assert!(read_frame(&mut input, &config).await.unwrap().is_none());
    }

    // Frozen pre-optimization serializer is the wire oracle. It deliberately
    // retains the old owned-map construction and separate header buffer.
    fn legacy_frame_bytes(frame: &Frame) -> Bytes {
        let mut metadata = frame.metadata.clone();
        metadata.int.insert(FRAME_TYPE_KEY, frame.kind.value());
        metadata.int.insert(METHOD_KEY, frame.method.clone());
        let mut header = BytesMut::new();
        header.put_u8(THRIFT_STRUCT);
        header.put_u8(0);
        if !metadata.string.is_empty() {
            header.put_u8(1);
            put_number(&mut header, metadata.string.len()).unwrap();
            for (key, value) in &metadata.string {
                put_string(&mut header, key).unwrap();
                put_string(&mut header, value).unwrap();
            }
        }
        if !metadata.int.is_empty() {
            header.put_u8(0x10);
            put_number(&mut header, metadata.int.len()).unwrap();
            for (&key, value) in &metadata.int {
                header.put_u16(key);
                put_string(&mut header, value).unwrap();
            }
        }
        while !header.len().is_multiple_of(4) {
            header.put_u8(0);
        }
        let len = FIXED_HEADER_LEN + header.len() + frame.payload.len();
        let mut output = BytesMut::with_capacity(len);
        output.put_u32((len - 4) as u32);
        output.put_u16(MAGIC);
        output.put_u16(STREAMING_FLAG);
        output.put_i32(frame.stream_id);
        output.put_u16((header.len() / 4) as u16);
        output.extend_from_slice(&header);
        output.extend_from_slice(&frame.payload);
        output.freeze()
    }

    #[test]
    fn queued_frames_own_wire_and_preserve_partial_vectored_writes() {
        let config = StreamConfig::default();
        for kind in [
            FrameType::Meta,
            FrameType::Header,
            FrameType::Data,
            FrameType::Trailer,
            FrameType::Reset,
        ] {
            for method_len in [0, 1, 12, 18, 19, 50, 80] {
                for payload_len in [0, 1, 2, 3, 19, 20, 21, 62, 100] {
                    let mut frame = Frame::new(
                        -17,
                        kind,
                        Bytes::from(vec![b'm'; method_len]),
                        Bytes::from(vec![b'p'; payload_len]),
                    );
                    if payload_len % 2 != 0 {
                        frame.metadata.insert("key", "value");
                    }
                    let expected = legacy_frame_bytes(&frame);
                    let mut short = config.clone();
                    short.max_frame_bytes = expected.len() - 1;
                    assert!(frame.encode_queued(&short).is_err());
                    let mut queued = frame.encode_queued(&config).unwrap();
                    assert_eq!(
                        matches!(queued, FrameBytes::Inline { .. }),
                        expected.len() <= INLINE_FRAME_CAPACITY
                    );
                    drop(frame);
                    let mut actual = Vec::new();
                    let mut step = 0;
                    while queued.has_remaining() {
                        assert_eq!(queued.chunks_vectored(&mut []), 0);
                        let mut slices = [IoSlice::new(&[])];
                        assert_eq!(queued.chunks_vectored(&mut slices), 1);
                        let count = (step % 7 + 1).min(slices[0].len());
                        actual.extend_from_slice(&slices[0][..count]);
                        queued.advance(count);
                        // Move the owner after every partial write.
                        queued = std::hint::black_box(queued);
                        step += 1;
                    }
                    assert_eq!(actual.as_slice(), expected.as_ref());
                    assert!(queued.chunk().is_empty());
                    let mut slices = [IoSlice::new(&[])];
                    assert_eq!(queued.chunks_vectored(&mut slices), 0);
                    queued.advance(0);
                }
            }
        }
    }

    #[test]
    fn borrowed_header_encoding_preserves_wire_order_overrides_and_padding() {
        let config = StreamConfig::default();
        for seed in 0..32usize {
            for kind in [
                FrameType::Meta,
                FrameType::Header,
                FrameType::Data,
                FrameType::Trailer,
                FrameType::Reset,
            ] {
                let mut frame = Frame::new(
                    -(seed as i32),
                    kind,
                    Bytes::from(vec![b'm'; seed]),
                    Bytes::from(vec![b'p'; seed * 3]),
                );
                for key in [0, 8, METHOD_KEY, 10, 26, FRAME_TYPE_KEY, 28, u16::MAX] {
                    if (usize::from(key) + seed) % 3 != 0 {
                        frame
                            .metadata
                            .int
                            .insert(key, Bytes::from(vec![b'x'; seed + 1]));
                    }
                }
                frame
                    .metadata
                    .insert(Bytes::from_static(&[0, 255]), "binary-key");
                frame.metadata.insert("text", Bytes::from(vec![b'v'; seed]));
                assert_eq!(frame.encode(&config).unwrap(), legacy_frame_bytes(&frame));
                let borrowed = Frame::encode_parts(
                    frame.stream_id,
                    frame.kind,
                    &frame.method,
                    &frame.metadata,
                    &frame.payload,
                    &config,
                )
                .unwrap();
                assert_eq!(borrowed, legacy_frame_bytes(&frame));
                let data = Frame::new(
                    frame.stream_id,
                    FrameType::Data,
                    frame.method.clone(),
                    frame.payload.clone(),
                );
                assert_eq!(
                    FrameTemplate::data(data.method.clone(), &config)
                        .unwrap()
                        .encode(data.stream_id, &data.payload, &config)
                        .unwrap(),
                    legacy_frame_bytes(&data)
                );
                let template = FrameTemplate::data_borrowed(&data.method, &config).unwrap();
                let expected = legacy_frame_bytes(&data);
                let id = data.stream_id;
                let payload = data.payload.clone();
                drop(data);
                drop(frame);
                assert_eq!(template.encode(id, &payload, &config).unwrap(), expected);
            }
        }
    }

    #[test]
    fn borrowed_service_preserves_sorted_override_and_effective_limits() {
        let config = StreamConfig::default();
        for original in [false, true] {
            for size in [0, 1, 3, 24, 255, 4096] {
                let service = vec![b's'; size];
                let mut metadata = Metadata::default();
                for key in [b"\0".as_slice(), b"is", b"isn\0", b"z", b"\xff"] {
                    metadata.insert(Bytes::copy_from_slice(key), "value");
                }
                if original {
                    metadata.insert("isn", Bytes::from(vec![0; 65536]));
                }
                metadata
                    .int
                    .insert(METHOD_KEY, Bytes::from_static(b"ignored method"));
                metadata
                    .int
                    .insert(FRAME_TYPE_KEY, Bytes::from_static(b"ignored type"));
                let before = metadata.clone();
                let mut expected = Frame::new(
                    -17,
                    FrameType::Header,
                    Bytes::from_static(b"M"),
                    Bytes::new(),
                );
                expected.metadata = metadata.clone();
                expected
                    .metadata
                    .insert("isn", Bytes::copy_from_slice(&service));
                let expected_wire = legacy_frame_bytes(&expected);
                let wire = Frame::encode_request_header(-17, b"M", &service, &metadata, &config)
                    .unwrap()
                    .into_bytes();
                assert_eq!(wire, expected_wire);
                assert_eq!(metadata, before);
                let mut limit = config.clone();
                limit.max_metadata_entries =
                    expected.metadata.int.len() + expected.metadata.string.len();
                limit.max_frame_bytes = wire.len();
                limit.max_header_bytes = wire.len() - FIXED_HEADER_LEN;
                assert_eq!(
                    Frame::encode_request_header(-17, b"M", &service, &metadata, &limit)
                        .unwrap()
                        .into_bytes(),
                    wire
                );
                limit.max_metadata_entries -= 1;
                assert!(
                    Frame::encode_request_header(-17, b"M", &service, &metadata, &limit).is_err()
                );
                limit.max_metadata_entries += 1;
                limit.max_header_bytes -= 1;
                assert!(
                    Frame::encode_request_header(-17, b"M", &service, &metadata, &limit).is_err()
                );
            }
        }
        let empty = Metadata::default();
        let oversized = vec![b'x'; 65536];
        assert!(Frame::encode_request_header(1, b"M", &oversized, &empty, &config).is_err());
    }

    #[test]
    fn overridden_values_and_effective_header_limits_are_preserved() {
        let mut config = StreamConfig::default();
        let mut frame = Frame::new(1, FrameType::Data, Bytes::from_static(b"M"), Bytes::new());
        let oversized = Bytes::from(vec![b'x'; usize::from(u16::MAX) + 1]);
        frame.metadata.int.insert(METHOD_KEY, oversized.clone());
        frame.metadata.int.insert(FRAME_TYPE_KEY, oversized.clone());
        config.max_metadata_entries = 2;
        let expected = legacy_frame_bytes(&frame);
        assert_eq!(frame.encode(&config).unwrap(), expected);
        assert!(FrameTemplate::new(&frame.metadata, &config).is_err());
        config.max_metadata_entries = 1;
        assert!(frame.encode(&config).is_err());
        assert!(FrameTemplate::data(frame.method.clone(), &config).is_err());
        config.max_metadata_entries = 2;
        config.max_header_bytes = expected.len() - FIXED_HEADER_LEN;
        assert!(frame.encode(&config).is_ok());
        config.max_header_bytes -= 1;
        assert!(frame.encode(&config).is_err());
        config.max_header_bytes += 1;
        config.max_frame_bytes = expected.len();
        assert!(frame.encode(&config).is_ok());
        config.max_frame_bytes -= 1;
        assert!(frame.encode(&config).is_err());
        config.max_frame_bytes = StreamConfig::default().max_frame_bytes;
        frame.method = oversized;
        assert!(frame.encode(&config).is_err());
    }

    async fn cached_data(cache: &mut PayloadCache, config: &StreamConfig, bytes: Bytes) -> Bytes {
        let wire = Frame::new(7, FrameType::Data, Bytes::from_static(b"Echo"), bytes)
            .encode(config)
            .unwrap();
        let mut reader = wire.as_ref();
        match read_frame_admitted(
            &mut reader,
            config,
            &mut BytesMut::new(),
            Some(cache),
            true,
            |_, _| Some(()),
        )
        .await
        .unwrap()
        {
            Some(FrameRead::Frame(frame, ())) => frame.payload,
            _ => panic!("missing DATA"),
        }
    }

    #[tokio::test]
    async fn tiny_queued_payloads_cannot_hide_retained_slabs_from_the_cache_budget() {
        let config = StreamConfig {
            connection_recv_bytes: 64 * 1024,
            shared_recv_bytes: 64 * 1024,
            ..Default::default()
        };
        let mut cache = PayloadCache::new(&config);
        // Isolate this connection bound from other tests' shared reservations.
        cache.shared_limit = usize::MAX;
        let mut held = Vec::new();
        for index in 0..33_u8 {
            held.push(cached_data(&mut cache, &config, Bytes::from(vec![index])).await);
            let large = cached_data(&mut cache, &config, Bytes::from(vec![index; 8191])).await;
            assert!(large.iter().all(|byte| *byte == index));
        }
        assert_eq!(cache.retired_small.iter().flatten().count(), 3);
        assert!(cache.small.is_some());
        let slabs = cache
            .small
            .iter()
            .chain(cache.retired_small.iter().flatten());
        assert!(
            slabs
                .map(|payload| payload.reservation.as_ref().unwrap().0)
                .sum::<usize>()
                <= 32 * 1024
        );
        for (index, bytes) in held.iter().enumerate() {
            assert_eq!(bytes.as_ref(), [index as u8]);
        }
        drop(cache);
        for (index, bytes) in held.iter().enumerate() {
            assert_eq!(bytes.as_ref(), [index as u8]);
        }
    }

    #[tokio::test]
    async fn small_payload_slabs_keep_held_views_across_rollover_and_drop() {
        let config = StreamConfig::default();
        let mut cache = PayloadCache::new(&config);
        let mut held = Vec::new();
        for (index, size) in [1, 1024, 2048, 4096, 8191, 8192, 65536]
            .into_iter()
            .cycle()
            .take(35)
            .enumerate()
        {
            let expected = Bytes::from(vec![index as u8; size]);
            let bytes = cached_data(&mut cache, &config, expected.clone()).await;
            held.push((bytes, expected));
        }
        drop(cache);
        for (bytes, expected) in held {
            assert_eq!(bytes, expected);
        }
        let mut cache = PayloadCache::new(&config);
        cache.shared_limit = 0;
        let expected = Bytes::from(vec![9; 1024]);
        assert_eq!(
            cached_data(&mut cache, &config, expected.clone()).await,
            expected
        );
        assert!(cache.small.is_none());
    }

    #[tokio::test]
    async fn cached_payload_views_survive_wraparound_and_reader_drop() {
        let config = StreamConfig::default();
        let mut cache = PayloadCache::new(&config);
        let mut retained = Vec::new();
        // Keep full payloads and small slices beyond several cache rotations.
        // Exercise changing sizes and fallback when matching buffers are held.
        for (index, size) in [1024, 65536, 1024 * 1024 + 1]
            .into_iter()
            .cycle()
            .take(15)
            .enumerate()
        {
            let expected = Bytes::from(vec![index as u8; size]);
            let payload = cached_data(&mut cache, &config, expected.clone()).await;
            retained.push((payload.slice(1..2), expected.slice(1..2)));
        }
        drop(cache);
        for (payload, expected) in retained {
            assert_eq!(payload, expected);
        }
    }

    #[tokio::test]
    async fn large_encoded_payloads_reuse_storage_within_configured_budgets() {
        let config = StreamConfig::default();
        let mut cache = PayloadCache::new(&config);
        for size in [1024 * 1024 + 19, 2 * 1024 * 1024 + 37] {
            let first = cached_data(&mut cache, &config, Bytes::from(vec![1; size])).await;
            let pointer = first.as_ptr();
            assert!(first.iter().all(|byte| *byte == 1));
            drop(first);
            let second = cached_data(&mut cache, &config, Bytes::from(vec![2; size])).await;
            assert_eq!(second.as_ptr(), pointer);
            assert!(second.iter().all(|byte| *byte == 2));
        }
    }

    #[tokio::test]
    async fn configured_cache_limit_falls_back_without_changing_payload_admission() {
        let size = 1024 * 1024 + 37;
        let config = StreamConfig {
            connection_recv_bytes: 4 * size + 4 * 8192,
            ..Default::default()
        };
        let mut cache = PayloadCache::new(&config);
        let retained = cached_data(&mut cache, &config, Bytes::from(vec![3; size])).await;
        assert_eq!(cache.slots.iter().flatten().count(), 1);
        let uncached = cached_data(&mut cache, &config, Bytes::from(vec![4; size + 1])).await;
        assert_eq!(uncached.len(), size + 1);
        assert!(uncached.iter().all(|byte| *byte == 4));
        assert_eq!(cache.slots.iter().flatten().count(), 1);
        assert_eq!(
            cache
                .slots
                .iter()
                .flatten()
                .map(|payload| { payload.reservation.as_ref().unwrap().0 })
                .sum::<usize>(),
            size
        );
        drop(cache);
        assert_eq!(retained.len(), size);
        assert!(retained.iter().all(|byte| *byte == 3));
    }

    #[tokio::test]
    async fn released_payloads_reuse_storage_but_smaller_payloads_do_not_pin_it() {
        let config = StreamConfig::default();
        let mut cache = PayloadCache::new(&config);
        let mut pointers = Vec::new();
        for _ in 0..4 {
            let payload = cached_data(&mut cache, &config, Bytes::from(vec![1; 65536])).await;
            pointers.push(payload.as_ptr());
        }
        for pointer in pointers {
            let payload = cached_data(&mut cache, &config, Bytes::from(vec![2; 65536])).await;
            assert_eq!(payload.as_ptr(), pointer);
            assert!(payload.iter().all(|byte| *byte == 2));
        }
        for _ in 0..4 {
            let payload = cached_data(&mut cache, &config, Bytes::from_static(b"short")).await;
            assert_eq!(payload, b"short"[..]);
        }
        for payload in cache.slots.iter_mut().flatten() {
            let size = payload.reservation.as_ref().unwrap().0;
            assert!(payload.bytes.try_reclaim(size));
            assert_eq!(payload.bytes.capacity(), size);
        }
    }

    #[tokio::test]
    async fn alternating_payload_sizes_keep_independent_reusable_allocations() {
        let config = StreamConfig::default();
        let mut cache = PayloadCache::new(&config);
        let sizes = [8192, 16384, 32768];
        let mut pointers = Vec::new();
        for size in sizes {
            let bytes = cached_data(&mut cache, &config, Bytes::from(vec![1; size])).await;
            pointers.push(bytes.as_ptr());
        }
        assert_eq!(cache.slots.iter().flatten().count(), 3);
        for (size, pointer) in sizes.into_iter().zip(pointers) {
            let bytes = cached_data(&mut cache, &config, Bytes::from(vec![2; size])).await;
            assert_eq!(bytes.as_ptr(), pointer);
            assert!(bytes.iter().all(|b| *b == 2));
        }
    }

    #[tokio::test]
    async fn cache_quota_failure_and_outstanding_views_use_uncached_payloads() {
        let config = StreamConfig::default();
        let expected = Bytes::from(vec![1; 8192]);
        let mut cache = PayloadCache::new(&config);
        // Deterministically force the cache reservation to fail, independently
        // of the concurrent tests' global cache usage. Queue admission succeeds.
        cache.shared_limit = 0;
        assert_eq!(
            cached_data(&mut cache, &config, expected.clone()).await,
            expected
        );
        assert!(cache.slots.iter().all(Option::is_none));

        let mut cache = PayloadCache::new(&config);
        let mut held = Vec::new();
        for _ in 0..4 {
            held.push(cached_data(&mut cache, &config, expected.clone()).await);
        }
        let pointers: Vec<_> = cache
            .slots
            .iter()
            .flatten()
            .map(|p| p.bytes.as_ptr())
            .collect();
        assert_eq!(pointers.len(), 4);
        for _ in 0..8 {
            assert_eq!(
                cached_data(&mut cache, &config, expected.clone()).await,
                expected
            );
        }
        assert_eq!(
            cache
                .slots
                .iter()
                .flatten()
                .map(|p| p.bytes.as_ptr())
                .collect::<Vec<_>>(),
            pointers
        );
        drop(cache);
        assert!(held.iter().all(|p| p == &expected));
    }

    #[tokio::test]
    async fn cached_reader_admits_before_reuse_and_releases_truncated_payload_reservation() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        struct Reservation(Arc<AtomicUsize>);
        impl Drop for Reservation {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        let config = StreamConfig::default();
        let mut cache = PayloadCache::new(&config);
        let frame = Frame::new(
            7,
            FrameType::Data,
            Bytes::from_static(b"Echo"),
            Bytes::from(vec![1; 8192]),
        );
        let wire = frame.encode(&config).unwrap();
        let mut input = wire.as_ref();
        let mut header = BytesMut::new();
        assert!(matches!(
            read_frame_admitted(
                &mut input,
                &config,
                &mut header,
                Some(&mut cache),
                true,
                |_, _| None::<()>
            )
            .await
            .unwrap(),
            Some(FrameRead::Discarded)
        ));
        assert!(input.is_empty());
        assert!(cache.slots.iter().all(Option::is_none));
        let retained = cached_data(&mut cache, &config, frame.payload.clone()).await;
        let active = Arc::new(AtomicUsize::new(0));
        let mut truncated = &wire[..wire.len() - 1];
        let result = read_frame_admitted(
            &mut truncated,
            &config,
            &mut header,
            Some(&mut cache),
            true,
            |_, _| {
                active.fetch_add(1, Ordering::Relaxed);
                Some(Reservation(active.clone()))
            },
        )
        .await;
        assert!(result.is_err());
        assert_eq!(active.load(Ordering::Relaxed), 0);
        assert_eq!(retained, frame.payload);

        let bounded = StreamConfig {
            connection_recv_bytes: 16,
            ..config
        };
        let mut cache = PayloadCache::new(&bounded);
        assert_eq!(
            cached_data(&mut cache, &bounded, frame.payload.clone()).await,
            frame.payload
        );
        assert!(cache.slots.iter().all(Option::is_none));
    }

    #[tokio::test]
    async fn cached_body_read_cancellation_and_eof_release_both_reservations() {
        use std::sync::Arc;

        use futures::FutureExt;
        use tokio::io::AsyncWriteExt;

        struct Reservation(Arc<AtomicUsize>);
        impl Drop for Reservation {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        let config = StreamConfig::default();
        for eof in [false, true] {
            let mut cache = PayloadCache::new(&config);
            // Fill every slot with a distinct allocation, then release all
            // views so the partial fifth frame must take a reusable buffer.
            let mut held = Vec::new();
            for _ in 0..4 {
                held.push(cached_data(&mut cache, &config, Bytes::from(vec![1; 8192])).await);
            }
            drop(held);
            assert_eq!(cache.slots.iter().flatten().count(), 4);
            let wire = Frame::new(
                7,
                FrameType::Data,
                Bytes::from_static(b"Echo"),
                Bytes::from(vec![2; 8192]),
            )
            .encode(&config)
            .unwrap();
            let (mut tx, mut rx) = tokio::io::duplex(wire.len());
            tx.write_all(&wire[..wire.len() - 1]).await.unwrap();
            let active = Arc::new(AtomicUsize::new(0));
            let mut header = BytesMut::new();
            let mut read = Box::pin(read_frame_admitted(
                &mut rx,
                &config,
                &mut header,
                Some(&mut cache),
                true,
                |_, _| {
                    active.fetch_add(1, Ordering::Relaxed);
                    Some(Reservation(active.clone()))
                },
            ));
            assert!(read.as_mut().now_or_never().is_none());
            assert_eq!(active.load(Ordering::Relaxed), 1);
            if eof {
                drop(tx);
                assert!(read.as_mut().await.is_err());
            }
            drop(read);
            assert_eq!(active.load(Ordering::Relaxed), 0);
            assert_eq!(cache.slots.iter().flatten().count(), 3);
        }
    }
    #[tokio::test]
    async fn small_payloads_bypass_cache_and_large_payloads_still_reuse() {
        let config = StreamConfig::default();
        let mut cache = PayloadCache::new(&config);
        for size in [1, 1024, 4096, 8191] {
            let expected = Bytes::from(vec![3; size]);
            let payload = cached_data(&mut cache, &config, expected.clone()).await;
            assert_eq!(payload, expected);
            assert!(cache.slots.iter().all(Option::is_none));
        }
        let first = cached_data(&mut cache, &config, Bytes::from(vec![4; 8192])).await;
        let pointer = first.as_ptr();
        drop(first);
        let second = cached_data(&mut cache, &config, Bytes::from(vec![5; 8192])).await;
        assert_eq!(second.as_ptr(), pointer);
        assert!(second.iter().all(|byte| *byte == 5));
    }

    #[test]
    fn data_fast_path_never_accepts_headers_rejected_by_full_decoder() {
        let config = StreamConfig::default();
        let wire = Frame::new(
            7,
            FrameType::Data,
            Bytes::from_static(b"Echo"),
            Bytes::new(),
        )
        .encode(&config)
        .unwrap();
        assert!(plain_data_header(&wire[FIXED_HEADER_LEN..], &config).unwrap());
        for index in FIXED_HEADER_LEN..wire.len() {
            for byte in 0..=255 {
                let mut mutated = wire.to_vec();
                mutated[index] = byte;
                if plain_data_header(&mutated[FIXED_HEADER_LEN..], &config).unwrap_or(false) {
                    assert_eq!(
                        Frame::decode(mutated.into(), &config).unwrap().kind,
                        FrameType::Data
                    );
                }
            }
        }
        let limit = StreamConfig {
            max_metadata_entries: 1,
            ..config
        };
        assert!(plain_data_header(&wire[FIXED_HEADER_LEN..], &limit).is_err());
    }

    #[tokio::test]
    async fn protocol_only_controls_preserve_metadata_and_owned_storage() {
        let config = StreamConfig::default();
        let short_limit = [0xff; 31];
        let long_first = [0xfe; 32];
        let large = vec![0xf0; 65535];
        for kind in [FrameType::Header, FrameType::Trailer] {
            for method in [
                None,
                Some(b"".as_slice()),
                Some(b"binary\0\xff".as_slice()),
                Some(short_limit.as_slice()),
                Some(long_first.as_slice()),
                Some(large.as_slice()),
            ] {
                let mut fields = BytesMut::from(&[THRIFT_STRUCT, 2, 0xaa, 0xbb][..]);
                fields.put_u8(0x10);
                put_number(&mut fields, 1).unwrap();
                fields.put_u16(FRAME_TYPE_KEY);
                put_string(&mut fields, b"3").unwrap();
                fields.put_u8(0x10);
                put_number(&mut fields, 1 + usize::from(method.is_some())).unwrap();
                fields.put_u16(FRAME_TYPE_KEY);
                put_string(&mut fields, &kind.value()).unwrap();
                if let Some(method) = method {
                    fields.put_u16(METHOD_KEY);
                    put_string(&mut fields, method).unwrap();
                }
                while fields.len() % 4 != 0 {
                    fields.put_u8(0);
                }
                let payload = b"opaque control payload";
                let mut wire = BytesMut::new();
                write_fixed_header(
                    -42,
                    FIXED_HEADER_LEN + fields.len() + payload.len(),
                    fields.len(),
                    &mut wire,
                );
                wire.extend_from_slice(&fields);
                wire.extend_from_slice(payload);
                let expected = Frame::decode(wire.clone().freeze(), &config).unwrap();
                let mut input = wire.as_ref();
                let mut scratch = BytesMut::new();
                let Some(FrameRead::Protocol(frame, (), metadata)) =
                    read_frame_admitted(&mut input, &config, &mut scratch, None, true, |_, _| {
                        Some(())
                    })
                    .await
                    .unwrap()
                else {
                    panic!("protocol-only control was not deferred");
                };
                assert_eq!(frame.stream_id, -42);
                assert_eq!(frame.kind, kind);
                assert_eq!(frame.payload, payload.as_slice());
                scratch.fill(0x55);
                drop(wire);
                assert_eq!(metadata.snapshot(), expected.metadata);
                let retained = metadata.clone();
                drop(metadata);
                assert_eq!(retained.snapshot(), expected.metadata);
            }
        }
    }

    #[test]
    fn protocol_control_fast_path_agrees_with_full_decoder_for_mutated_headers() {
        let config = StreamConfig::default();
        for kind in [FrameType::Header, FrameType::Trailer] {
            let wire = Frame::new(-1, kind, Bytes::from_static(b"method"), Bytes::new())
                .encode(&config)
                .unwrap();
            for index in FIXED_HEADER_LEN..wire.len() {
                for byte in 0..=255 {
                    let mut mutated = wire.to_vec();
                    mutated[index] = byte;
                    if let Ok(Some(parsed)) = protocol_header(&mutated[FIXED_HEADER_LEN..], &config)
                    {
                        let protocol = ProtocolMetadata {
                            kind: parsed.kind,
                            method: parsed.method.map(ProtocolMethod::copy_from_slice),
                        };
                        let full = Frame::decode(mutated.into(), &config).unwrap();
                        assert_eq!(full.kind, protocol.kind);
                        assert_eq!(full.metadata, protocol.snapshot());
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn request_headers_keep_lazy_owned_binary_fields_and_complete_snapshots() {
        let config = StreamConfig::default();
        for method_len in [0, 31, 32, 65535] {
            for service_len in [0, 31, 32, 65535] {
                let method = vec![0xff; method_len];
                let service = vec![0xfe; service_len];
                let mut frame =
                    Frame::new(42, FrameType::Header, method.clone().into(), Bytes::new());
                frame
                    .metadata
                    .insert(Bytes::from_static(b"isn"), service.clone());
                let wire = frame.encode(&config).unwrap();
                let full = Frame::decode(wire.clone(), &config).unwrap();
                let mut input = wire.as_ref();
                let mut scratch = BytesMut::new();
                let Some(FrameRead::Request(_, (), request)) =
                    read_frame_admitted(&mut input, &config, &mut scratch, None, true, |_, _| {
                        Some(())
                    })
                    .await
                    .unwrap()
                else {
                    panic!("request was not deferred");
                };
                assert_eq!(request.method(), method);
                assert_eq!(request.service(), service);
                assert!(request.decoded.get().is_none());
                scratch.fill(0x55);
                drop(wire);
                assert_eq!(request.metadata(), &full.metadata);
                let retained = request.metadata().clone();
                drop(request);
                assert_eq!(retained, full.metadata);
            }
        }
    }

    #[test]
    fn request_header_fast_path_matches_full_decoder_mutations_and_duplicate_fields() {
        let config = StreamConfig::default();
        let mut fields = BytesMut::from(&[THRIFT_STRUCT, 0][..]);
        for service in [b"first".as_slice(), b"last\0\xff".as_slice()] {
            fields.put_u8(1);
            put_number(&mut fields, 1).unwrap();
            put_string(&mut fields, b"isn").unwrap();
            put_string(&mut fields, service).unwrap();
        }
        fields.put_u8(0x10);
        put_number(&mut fields, 2).unwrap();
        fields.put_u16(FRAME_TYPE_KEY);
        put_string(&mut fields, b"2").unwrap();
        fields.put_u16(METHOD_KEY);
        put_string(&mut fields, b"method").unwrap();
        while fields.len() % 4 != 0 {
            fields.put_u8(0);
        }
        let mut wire = BytesMut::new();
        write_fixed_header(7, FIXED_HEADER_LEN + fields.len(), fields.len(), &mut wire);
        wire.extend_from_slice(&fields);
        for index in FIXED_HEADER_LEN..wire.len() {
            for byte in 0..=255 {
                let mut mutated = wire.to_vec();
                mutated[index] = byte;
                if let Ok(Some(parsed)) = protocol_header(&mutated[FIXED_HEADER_LEN..], &config) {
                    let actual = match parsed.service {
                        Some(service) => RequestMetadata::new(parsed.method, service)
                            .metadata()
                            .clone(),
                        None => ProtocolMetadata {
                            kind: parsed.kind,
                            method: parsed.method.map(ProtocolMethod::copy_from_slice),
                        }
                        .snapshot(),
                    };
                    let full = Frame::decode(mutated.into(), &config).unwrap();
                    assert_eq!(actual, full.metadata);
                }
            }
        }
        let limited = StreamConfig {
            max_metadata_entries: 3,
            ..config
        };
        assert!(protocol_header(&fields, &limited).is_err());
        assert!(Frame::decode(wire.freeze(), &limited).is_err());
    }

    #[tokio::test]
    async fn connection_data_headers_reuse_storage_and_control_metadata_survives() {
        let config = StreamConfig::default();
        let data = Frame::new(
            7,
            FrameType::Data,
            Bytes::from_static(b"Echo"),
            Bytes::from_static(b"payload"),
        );
        let mut control = Frame::new(
            7,
            FrameType::Trailer,
            Bytes::from_static(b"Echo"),
            Bytes::new(),
        );
        control.metadata.insert("key", "value");
        let wire = [
            data.encode(&config).unwrap(),
            data.encode(&config).unwrap(),
            control.encode(&config).unwrap(),
        ]
        .concat();
        let mut reader = wire.as_slice();
        let mut header = BytesMut::with_capacity(128);
        let pointer = header.as_ptr();
        for kind in [FrameType::Data, FrameType::Data, FrameType::Trailer] {
            let Some(FrameRead::Frame(frame, ())) =
                read_frame_admitted(&mut reader, &config, &mut header, None, true, |_, _| {
                    Some(())
                })
                .await
                .unwrap()
            else {
                panic!("missing frame")
            };
            assert_eq!(frame.kind, kind);
            assert_eq!(header.as_ptr(), pointer);
            if kind == FrameType::Data {
                assert!(frame.metadata.int.is_empty());
                assert_eq!(frame.payload, data.payload);
            } else {
                assert_eq!(frame.metadata.get("key").unwrap(), "value");
            }
        }
    }

    #[test]
    fn cloned_data_templates_preserve_wire_across_inline_and_heap_sizes() {
        let config = StreamConfig::default();
        for method_len in [0, 1, 12, 15, 16, 17, 31, 64, 300] {
            let method = Bytes::from(vec![b'm'; method_len]);
            let original = FrameTemplate::data(method.clone(), &config).unwrap();
            let template = original.clone();
            drop(original);
            for stream_id in [-17, 0, 23] {
                for payload_len in [0, 1, 1024] {
                    let payload = Bytes::from(vec![0x71; payload_len]);
                    let expected =
                        Frame::new(stream_id, FrameType::Data, method.clone(), payload.clone());
                    let encoded = template.encode(stream_id, &payload, &config).unwrap();
                    assert_eq!(encoded, legacy_frame_bytes(&expected));
                    let decoded = Frame::decode(encoded, &config).unwrap();
                    assert_eq!(decoded.method, method);
                    assert_eq!(decoded.payload, payload);
                }
            }
        }
    }

    #[test]
    fn segmented_frame_cursor_handles_short_writes_and_iovec_limits() {
        let config = StreamConfig::default();
        let template = FrameTemplate::data(Bytes::from_static(b"chat"), &config).unwrap();
        let chunks: Vec<_> = (0..100).map(|i| Bytes::from(vec![i; 257])).collect();
        let payload: Vec<_> = chunks
            .iter()
            .flat_map(|chunk| chunk.iter().copied())
            .collect();
        let expected = template.encode(-1, &payload, &config).unwrap();
        for slots in [1, 2, 64, 128] {
            for write_limit in [1, 3, 257, 4096, usize::MAX] {
                let mut frame = template
                    .encode_linked(-1, payload.len(), payload.len(), &config, |out| {
                        for chunk in &chunks {
                            out.insert(chunk.clone());
                        }
                        Ok(())
                    })
                    .unwrap();
                let mut actual = Vec::new();
                while frame.has_remaining() {
                    let mut slices = vec![IoSlice::new(&[]); slots];
                    let count = frame.chunks_vectored(&mut slices);
                    assert!(count > 0);
                    let mut available = write_limit;
                    let start = actual.len();
                    for slice in &slices[..count] {
                        let len = slice.len().min(available);
                        actual.extend_from_slice(&slice[..len]);
                        available -= len;
                    }
                    frame.advance(actual.len() - start);
                    assert_eq!(frame.remaining(), expected.len() - actual.len());
                }
                assert!(frame.chunk().is_empty());
                assert_eq!(actual, expected);
            }
        }
    }

    #[test]
    fn signed_ids_all_frame_types_and_binary_metadata() {
        let cfg = StreamConfig::default();
        for id in [0, -1, i32::MIN, i32::MAX, 1] {
            for kind in [
                FrameType::Meta,
                FrameType::Header,
                FrameType::Data,
                FrameType::Trailer,
                FrameType::Reset,
            ] {
                let mut frame = Frame::new(
                    id,
                    kind,
                    Bytes::from_static(b"chat"),
                    Bytes::from_static(b"\0\xff"),
                );
                frame
                    .metadata
                    .insert(Bytes::from_static(b"\xff"), Bytes::from_static(b"\0\x80"));
                let decoded = Frame::decode(frame.encode(&cfg).unwrap(), &cfg).unwrap();
                assert_eq!(decoded.stream_id, id);
                assert_eq!(decoded.kind, kind);
                assert_eq!(decoded.payload, frame.payload);
                assert_eq!(decoded.metadata.get("missing"), None);
                assert_eq!(decoded.metadata.string, frame.metadata.string);
            }
        }
    }
    #[test]
    fn every_truncation_and_length_overflow_is_rejected() {
        let cfg = StreamConfig::default();
        let bytes = Frame::new(
            -1,
            FrameType::Header,
            Bytes::from_static(b"chat"),
            Bytes::new(),
        )
        .encode(&cfg)
        .unwrap();
        for len in 0..bytes.len() {
            assert!(Frame::decode(bytes.slice(..len), &cfg).is_err());
        }
        let mut invalid = bytes.to_vec();
        invalid[12..14].copy_from_slice(&u16::MAX.to_be_bytes());
        assert!(Frame::decode(invalid.into(), &cfg).is_err());
    }
    #[test]
    fn bounded_seeded_mutations_never_panic_and_accepted_frames_roundtrip() {
        let config = StreamConfig {
            max_frame_bytes: 4096,
            max_header_bytes: 512,
            max_metadata_entries: 32,
            ..Default::default()
        };
        let seed = Frame::new(
            -1,
            FrameType::Header,
            Bytes::from_static(b"chat"),
            Bytes::from_static(b"payload"),
        )
        .encode(&config)
        .unwrap();
        let mut rng = 0x9e3779b97f4a7c15u64;
        let mut random = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for index in 0..10000 {
            let mut bytes = if index % 2 == 0 {
                seed.to_vec()
            } else {
                vec![0; (random() % 512) as usize]
            };
            if index % 2 == 0 {
                for _ in 0..1 + random() % 8 {
                    let offset = (random() as usize) % bytes.len();
                    bytes[offset] = random() as u8;
                }
            } else {
                for byte in &mut bytes {
                    *byte = random() as u8;
                }
            }
            if let Ok(mut frame) = Frame::decode(bytes.into(), &config) {
                // Encoder canonicalizes the two reserved fields; omitted method
                // is semantically empty and a numeric frame type is normalized.
                let encoded = frame.encode(&config).unwrap();
                frame.metadata.int.insert(9, frame.method.clone());
                frame
                    .metadata
                    .int
                    .insert(27, Bytes::from((frame.kind as u8).to_string()));
                assert_eq!(Frame::decode(encoded, &config).unwrap(), frame);
            }
        }
    }

    #[test]
    fn only_magic_and_flag_select_streaming() {
        let mut prefix = [0; 8];
        prefix[4..6].copy_from_slice(&MAGIC.to_be_bytes());
        assert!(!matches_prefix(&prefix));
        prefix[7] = 2;
        assert!(matches_prefix(&prefix));
        prefix[4] = 0;
        assert!(!matches_prefix(&prefix));
    }
}
