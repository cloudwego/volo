//! TTheader is a transport protocol designed by CloudWeGo.
//!
//! For more information, please visit
//! <https://www.cloudwego.io/docs/kitex/reference/transport_protocol_ttheader/>

#![allow(clippy::mutable_key_type)]

use std::{collections::HashMap, fmt::Write as _, net::SocketAddr, time::Duration};

use bytes::{Buf, BufMut, Bytes, BytesMut};
use linkedbytes::LinkedBytes;
use metainfo::{Backward, Forward};
use num_enum::TryFromPrimitive;
use pilota::thrift::{
    ProtocolException, ProtocolExceptionKind, ThriftException, new_protocol_exception,
};
use tokio::io::{AsyncBufReadExt, AsyncRead};
use tracing::{trace, warn};
use volo::{FastStr, context::Role, util::buf_reader::BufReader};

use super::MakeZeroCopyCodec;
use crate::{
    BizError, EntryMessage, ThriftMessage,
    codec::default::{ZeroCopyDecoder, ZeroCopyEncoder},
    context::ThriftContext,
};

/// [`MakeTTHeaderCodec`] implements [`MakeZeroCopyCodec`] to create [`TTHeaderEncoder`] and
/// [`TTHeaderDecoder`].
#[derive(Clone)]
pub struct MakeTTHeaderCodec<Inner: MakeZeroCopyCodec> {
    inner: Inner,
}

impl<Inner: MakeZeroCopyCodec> MakeTTHeaderCodec<Inner> {
    pub fn new(inner: Inner) -> Self {
        Self { inner }
    }
}

impl<Inner: MakeZeroCopyCodec> MakeZeroCopyCodec for MakeTTHeaderCodec<Inner> {
    type Encoder = TTHeaderEncoder<Inner::Encoder>;

    type Decoder = TTHeaderDecoder<Inner::Decoder>;

    fn make_codec(&self) -> (Self::Encoder, Self::Decoder) {
        let (encoder, decoder) = self.inner.make_codec();
        (TTHeaderEncoder::new(encoder), TTHeaderDecoder::new(decoder))
    }
}

/// This is used to tell the encoder to encode TTHeader at server side.
pub struct HasTTHeader;

struct BizErrorExtra(FastStr);

#[derive(Clone)]
pub struct TTHeaderDecoder<D: ZeroCopyDecoder> {
    inner: D,
    receive_frame: super::DecodeBuffer,
}

impl<D: ZeroCopyDecoder> TTHeaderDecoder<D> {
    pub fn new(inner: D) -> Self {
        Self {
            inner,
            receive_frame: super::DecodeBuffer::default(),
        }
    }
}

/// 4-bytes length + 2-bytes magic
///
/// <https://www.cloudwego.io/docs/kitex/reference/transport_protocol_ttheader/>
pub const HEADER_DETECT_LENGTH: usize = 6;

impl<D> ZeroCopyDecoder for TTHeaderDecoder<D>
where
    D: ZeroCopyDecoder,
{
    fn decode<Msg: Send + EntryMessage, Cx: ThriftContext>(
        &mut self,
        cx: &mut Cx,
        bytes: &mut Bytes,
    ) -> Result<Option<ThriftMessage<Msg>>, ThriftException> {
        if bytes.len() < HEADER_DETECT_LENGTH {
            // not enough bytes to detect, must not be TTHeader, so just forward to inner
            return self.inner.decode(cx, bytes);
        }

        if is_ttheader(&bytes[..HEADER_DETECT_LENGTH]) {
            let _size = bytes.get_u32() as usize;
            // decode ttheader
            decode(cx, bytes)?;
            // set has ttheader flag
            crate::context::fields::set_header(cx);
        }
        // decode inner
        self.inner.decode(cx, bytes)
    }

    async fn decode_async<
        Msg: Send + EntryMessage,
        Cx: ThriftContext,
        R: AsyncRead + Unpin + Send + Sync,
    >(
        &mut self,
        cx: &mut Cx,
        reader: &mut BufReader<R>,
    ) -> Result<Option<ThriftMessage<Msg>>, ThriftException> {
        // check if is ttheader
        if let Ok(buf) = reader.fill_buf_at_least(HEADER_DETECT_LENGTH).await {
            if is_ttheader(buf) {
                // read all the data out, and call inner decode instead of decode_async
                let size = u32::from_be_bytes(buf[0..4].try_into().unwrap()) as usize;
                cx.stats_mut().set_read_size(size + 4);

                reader.consume(4);
                let mut buffer = self.receive_frame.read(reader, size).await?;

                cx.stats_mut().record_read_end_at();

                // decode ttheader
                decode(cx, &mut buffer)?;
                // set has ttheader flag
                crate::context::fields::set_header(cx);
                // decode inner
                self.inner.decode(cx, &mut buffer)
            } else {
                // no TTHeader, just forward to inner decoder
                self.inner.decode_async(cx, reader).await
            }
        } else {
            self.inner.decode_async(cx, reader).await
        }
    }
}

// Checks if the first 6 bytes are a valid TTHeader.
pub fn is_ttheader(buf: &[u8]) -> bool {
    buf[4..6] == [0x10, 0x00]
}

#[derive(Clone)]
pub struct TTHeaderEncoder<E: ZeroCopyEncoder> {
    inner: E,
    inner_size: usize, // used to cache the size
    dest_address: String,
    cached_ip: Option<SocketAddr>,
}

impl<E: ZeroCopyEncoder> TTHeaderEncoder<E> {
    pub fn new(inner: E) -> Self {
        Self {
            inner,
            inner_size: 0,
            dest_address: String::new(),
            cached_ip: None,
        }
    }
}

impl<E> ZeroCopyEncoder for TTHeaderEncoder<E>
where
    E: ZeroCopyEncoder,
{
    fn encode<Msg: Send + EntryMessage, Cx: ThriftContext>(
        &mut self,
        cx: &mut Cx,
        linked_bytes: &mut LinkedBytes,
        msg: ThriftMessage<Msg>,
    ) -> Result<(), ThriftException> {
        let dst = linked_bytes.bytes_mut();
        // only encode ttheader if role is client or server has detected ttheader in decode
        if cx.rpc_info().role() == Role::Client || crate::context::fields::has_header(cx) {
            // encode ttheader first
            encode(cx, dst, self.inner_size, &self.dest_address)?;
        }
        self.inner.encode(cx, linked_bytes, msg)
    }

    fn size<Msg: Send + EntryMessage, Cx: ThriftContext>(
        &mut self,
        cx: &mut Cx,
        msg: &ThriftMessage<Msg>,
    ) -> Result<(usize, usize), ThriftException> {
        let (real_size, malloc_size) = self.inner.size(cx, msg)?;
        self.inner_size = real_size;
        // only calc ttheader size if role is client or server has detected ttheader in decode
        if cx.rpc_info().role() == Role::Client || crate::context::fields::has_header(cx) {
            let size = encode_size(cx, &mut self.dest_address, &mut self.cached_ip)?;
            Ok((real_size + size, malloc_size + size))
        } else {
            Ok((real_size, malloc_size))
        }
    }
}

pub const TT_HEADER_MAGIC: u16 = 0x1000;

mod info {
    pub const INFO_PADDING: u8 = 0x00;
    pub const INFO_KEY_VALUE: u8 = 0x01;
    pub const INFO_INT_KEY_VALUE: u8 = 0x10;
    pub const ACL_TOKEN_KEY_VALUE: u8 = 0x11;
}

// remote ip
pub(crate) const HEADER_TRANS_REMOTE_ADDR: &str = "rip";
// the connection peer will shutdown later, so it send back the header to tell client to close the
// connection.
pub(crate) const HEADER_CONNECTION_READY_TO_RESET: &str = "crrst";
pub(crate) const TT_HEADER_BIZ_STATUS_KEY: &str = "biz-status";
pub(crate) const TT_HEADER_BIZ_MESSAGE_KEY: &str = "biz-message";
pub(crate) const TT_HEADER_BIZ_EXTRA_KEY: &str = "biz-extra";

/// IDL service name header key for multi-service routing.
pub const HEADER_IDL_SERVICE_NAME: &str = "isn";

#[derive(TryFromPrimitive, Clone, Copy, Default)]
#[repr(u8)]
pub enum ProtocolId {
    #[default]
    Binary = 0,
    Compact = 2,   // Apache Thrift compact protocol
    CompactV2 = 3, // fbthrift compact protocol
    Protobuf = 4,
}

#[derive(PartialEq, Eq, Hash, Clone, Copy, TryFromPrimitive)]
#[repr(u16)]
pub enum IntMetaKey {
    FromService = 3,

    ToService = 6,
    ToMethod = 9,
    DestAddress = 11,

    // in ms
    RPCTimeout = 12,
    // in ms
    ConnTimeout = 17,
    // always set to 3
    WithHeader = 16,

    MsgType = 22,
}

/// TTHeader Protocol detailed:
/// <https://www.cloudwego.io/docs/kitex/reference/transport_protocol_ttheader/>
///
/// +-------------2Byte--------------|-------------2Byte-------------+
/// +----------------------------------------------------------------+
/// | 0|                          LENGTH                             |
/// +----------------------------------------------------------------+
/// | 0|       HEADER MAGIC          |            FLAGS              |
/// +----------------------------------------------------------------+
/// |                         SEQUENCE NUMBER                        |
/// +----------------------------------------------------------------+
/// | 0|     Header Size(/32)        | ...
/// +---------------------------------
///
/// Header is of variable size:
/// (and starts at offset 14)
///
/// +----------------------------------------------------------------+
/// | PROTOCOL ID  |NUM TRANSFORMS . |TRANSFORM 0 ID (uint8)|
/// +----------------------------------------------------------------+
/// |  TRANSFORM 0 DATA ...
/// +----------------------------------------------------------------+
/// |         ...                              ...                   |
/// +----------------------------------------------------------------+
/// |        INFO 0 ID (uint8)      |       INFO 0  DATA ...
/// +----------------------------------------------------------------+
/// |         ...                              ...                   |
/// +----------------------------------------------------------------+
/// |                                                                |
/// |                              PAYLOAD                           |
/// |                                                                |
/// +----------------------------------------------------------------+
// if anyone changed this function, please make sure the encode_size is in sync
pub(crate) fn encode<Cx: ThriftContext>(
    cx: &mut Cx,
    dst: &mut BytesMut,
    size: usize,
    dest_address: &str,
) -> Result<(), ThriftException> {
    metainfo::METAINFO.with(|metainfo| {
        let metainfo = metainfo.borrow_mut();
        let zero_index = dst.len();
        // Alloc 4-byte space as length
        dst.reserve(4);
        unsafe {
            dst.advance_mut(4);
        }

        // tt header magic
        dst.put_u16(TT_HEADER_MAGIC);
        // flags
        dst.put_u16(0);
        let seq_id = cx.seq_id();
        dst.put_u32(seq_id as u32); // TODO: thrift seq_id is i32, tt header is u32?

        // Alloc 2-byte space as header length
        dst.reserve(2);
        unsafe {
            dst.advance_mut(2);
        }

        // protocol_id
        let protocol_id = crate::context::fields::protocol(cx);
        dst.put_u8(protocol_id as u8);
        dst.put_u8(0); // TODO: item.transform_ids_num

        // TODO: item.transform_ids
        // if let Some(ids) = &item.transform_ids {
        //     dst.put_slice(ids);
        // }

        let role = cx.rpc_info().role();

        // Write string KV start.

        let has_string_kv = match role {
            Role::Client => {
                metainfo.get_all_persistents().is_some()
                    || metainfo.get_all_transients().is_some()
                    || cx.idl_service_name().is_some()
            }
            Role::Server => {
                metainfo.get_all_backward_transients().is_some()
                    || cx.encode_conn_reset()
                    || cx.stats().biz_error().is_some()
            }
        };

        if has_string_kv {
            dst.put_u8(info::INFO_KEY_VALUE);
            let string_kv_index = dst.len();
            let mut string_kv_len = 0_u16;
            dst.reserve(2);
            unsafe {
                dst.advance_mut(2);
            }

            match role {
                Role::Client => {
                    if let Some(ap) = metainfo.get_all_persistents() {
                        for (key, value) in ap {
                            let key_len = metainfo::RPC_PREFIX_PERSISTENT.len() + key.len();
                            dst.put_u16(key_len as u16);
                            dst.put_slice(metainfo::RPC_PREFIX_PERSISTENT.as_bytes());
                            dst.put_slice(key.as_bytes());
                            dst.put_u16(value.len() as u16);
                            dst.put_slice(value.as_bytes());
                            string_kv_len += 1;
                        }
                    }
                    if let Some(at) = metainfo.get_all_transients() {
                        for (key, value) in at {
                            let key_len = metainfo::RPC_PREFIX_TRANSIENT.len() + key.len();
                            dst.put_u16(key_len as u16);
                            dst.put_slice(metainfo::RPC_PREFIX_TRANSIENT.as_bytes());
                            dst.put_slice(key.as_bytes());
                            dst.put_u16(value.len() as u16);
                            dst.put_slice(value.as_bytes());
                            string_kv_len += 1;
                        }
                    }
                    // Write IDL service name (ISN) for multi-service routing
                    if let Some(isn) = cx.idl_service_name() {
                        dst.put_u16(HEADER_IDL_SERVICE_NAME.len() as u16);
                        dst.put_slice(HEADER_IDL_SERVICE_NAME.as_bytes());
                        dst.put_u16(isn.len() as u16);
                        dst.put_slice(isn.as_bytes());
                        string_kv_len += 1;
                    }
                }
                Role::Server => {
                    if let Some(at) = metainfo.get_all_backward_transients() {
                        for (key, value) in at {
                            let key_len = metainfo::RPC_PREFIX_BACKWARD.len() + key.len();
                            dst.put_u16(key_len as u16);
                            dst.put_slice(metainfo::RPC_PREFIX_BACKWARD.as_bytes());
                            dst.put_slice(key.as_bytes());
                            dst.put_u16(value.len() as u16);
                            dst.put_slice(value.as_bytes());
                            string_kv_len += 1;
                        }
                    }
                    if cx.encode_conn_reset() {
                        dst.put_u16(5);
                        dst.put_slice("crrst".as_bytes());
                        dst.put_u16(1);
                        dst.put_slice("1".as_bytes());
                        string_kv_len += 1;
                    }

                    if let Some(biz_error) = cx.stats().biz_error() {
                        let mut ibuf = itoa::Buffer::new();
                        let status_code = ibuf.format(biz_error.status_code);
                        dst.put_u16(TT_HEADER_BIZ_STATUS_KEY.len() as u16);
                        dst.put_slice(TT_HEADER_BIZ_STATUS_KEY.as_bytes());
                        dst.put_u16(status_code.len() as u16);
                        dst.put_slice(status_code.as_bytes());
                        string_kv_len += 1;

                        dst.put_u16(TT_HEADER_BIZ_MESSAGE_KEY.len() as u16);
                        dst.put_slice(TT_HEADER_BIZ_MESSAGE_KEY.as_bytes());
                        dst.put_u16(biz_error.status_message.len() as u16);
                        dst.put_slice(biz_error.status_message.as_bytes());
                        string_kv_len += 1;

                        if let Some(extra) = &biz_error.extra {
                            let extra_str = if let Some(extra) =
                                cx.extensions().get::<BizErrorExtra>().map(|e| e.0.clone())
                            {
                                extra
                            } else {
                                sonic_rs::to_string(&extra)
                                    .expect("encode biz error extra")
                                    .into()
                            };
                            dst.put_u16(TT_HEADER_BIZ_EXTRA_KEY.len() as u16);
                            dst.put_slice(TT_HEADER_BIZ_EXTRA_KEY.as_bytes());
                            dst.put_u16(extra_str.len() as u16);
                            dst.put_slice(extra_str.as_bytes());
                            string_kv_len += 1;
                        }
                    }
                }
            }

            let mut buf = &mut dst[string_kv_index..string_kv_index + 2];
            buf.put_u16(string_kv_len);
        }

        // Write int KV start.
        dst.put_u8(info::INFO_INT_KEY_VALUE);
        let int_kv_index = dst.len();
        let mut int_kv_len = 0_u16;
        dst.reserve(2);
        unsafe {
            dst.advance_mut(2);
        }

        match role {
            Role::Server => {
                let msg_type: u8 = cx.msg_type().into();
                dst.put_u16(IntMetaKey::MsgType as u16);
                dst.put_u16(1);
                dst.put_slice(&[msg_type]);
                int_kv_len += 1;
            }

            Role::Client => {
                // WithHeader
                dst.put_u16(IntMetaKey::WithHeader as u16);
                dst.put_u16(1);
                dst.put_slice("3".as_bytes());
                int_kv_len += 1;

                // Config
                let config = cx.rpc_info().config();
                if let Some(timeout) = config.rpc_timeout() {
                    let mut timeout_buf = itoa::Buffer::new();
                    let timeout = timeout_buf.format(timeout.as_millis());
                    dst.put_u16(IntMetaKey::RPCTimeout as u16);
                    dst.put_u16(timeout.len() as u16);
                    dst.put_slice(timeout.as_bytes());
                    int_kv_len += 1;
                }

                if let Some(timeout) = config.connect_timeout() {
                    let mut timeout_buf = itoa::Buffer::new();
                    let timeout = timeout_buf.format(timeout.as_millis());
                    dst.put_u16(IntMetaKey::ConnTimeout as u16);
                    dst.put_u16(timeout.len() as u16);
                    dst.put_slice(timeout.as_bytes());
                    int_kv_len += 1;
                }

                // Caller
                let caller = cx.rpc_info().caller();
                let svc = caller.service_name_ref();
                dst.put_u16(IntMetaKey::FromService as u16);
                dst.put_u16(svc.len() as u16);
                dst.put_slice(svc.as_bytes());
                int_kv_len += 1;

                // Callee
                let callee = cx.rpc_info().callee();
                let method = cx.rpc_info().method();
                dst.put_u16(IntMetaKey::ToMethod as u16);
                dst.put_u16(method.len() as u16);
                dst.put_slice(method.as_bytes());
                int_kv_len += 1;

                let svc = callee.service_name_ref();
                dst.put_u16(IntMetaKey::ToService as u16);
                dst.put_u16(svc.len() as u16);
                dst.put_slice(svc.as_bytes());
                int_kv_len += 1;

                if callee.address.is_some() {
                    dst.put_u16(IntMetaKey::DestAddress as u16);
                    dst.put_u16(dest_address.len() as u16);
                    dst.put_slice(dest_address.as_bytes());
                    int_kv_len += 1;
                }
            }
        };

        // fill int kv length
        let mut buf = &mut dst[int_kv_index..int_kv_index + 2];
        buf.put_u16(int_kv_len);

        // write padding
        let overflow = (dst.len() - 14 - zero_index) % 4;
        let padding = (4 - overflow) % 4;
        (0..padding).for_each(|_| dst.put_u8(0));

        // fill header length
        let header_size = dst.len() - zero_index;
        let mut buf = &mut dst[zero_index + 12..zero_index + 12 + 2];
        let written_header_size = (header_size - 14) / 4;

        if let Ok(written_header_size) = written_header_size.try_into() {
            buf.put_u16(written_header_size);
            trace!(
                "[VOLO] encode ttheader write header size: {}",
                written_header_size
            );
        } else {
            return Err(ProtocolException::new(
                ProtocolExceptionKind::SizeLimit,
                format!("ttheader header size {written_header_size} overflows u16"),
            ));
        }

        let size = header_size + size;

        // fill length
        let mut buf = &mut dst[zero_index..zero_index + 4];
        if let Ok(ttheader_size) = (size - 4).try_into() {
            buf.put_u32(ttheader_size);
            trace!(
                "[VOLO] encode ttheader write length size: {}",
                ttheader_size
            );
        } else {
            return Err(ProtocolException::new(
                ProtocolExceptionKind::SizeLimit,
                format!("ttheader size {size} overflows u32"),
            ));
        }
        Ok(())
    })?;
    Ok(())
}

// this must be with sync to the encode impl
pub(crate) fn encode_size<Cx: ThriftContext>(
    cx: &mut Cx,
    dest_address: &mut String,
    cached_ip: &mut Option<SocketAddr>,
) -> Result<usize, ThriftException> {
    // The encoder owns this scratch buffer; size and encode run without an await between them.
    let thrift_cx = cx;
    Ok(metainfo::METAINFO.with(|metainfo| {
        let metainfo = metainfo.borrow_mut();
        let mut len = 0;
        // 4-byte space as length
        len += 4;

        // tt header magic
        len += 2;
        // flags
        len += 2;
        // seq id
        len += 4;

        // 2-byte space as header length
        len += 2;

        // protocol_id
        len += 1; // TODO: item.protocol_id as u8(0=Binary; 2=Compact)
        len += 1; // TODO: item.transform_ids_num

        // TODO: item.transform_ids
        // if let Some(ids) = &item.transform_ids {
        //     dst.put_slice(ids);
        // }

        let role = thrift_cx.rpc_info().role();

        // Write string KV start.

        let has_string_kv = match role {
            Role::Client => {
                metainfo.get_all_persistents().is_some()
                    || metainfo.get_all_transients().is_some()
                    || thrift_cx.idl_service_name().is_some()
            }
            Role::Server => {
                metainfo.get_all_backward_transients().is_some()
                    || thrift_cx.encode_conn_reset()
                    || thrift_cx.stats().biz_error().is_some()
            }
        };

        if has_string_kv {
            // info key value
            len += 1;
            // string kv len
            len += 2;

            match role {
                Role::Client => {
                    if let Some(ap) = metainfo.get_all_persistents() {
                        for (key, value) in ap {
                            let key_len = metainfo::RPC_PREFIX_PERSISTENT.len() + key.len();
                            len += 2;
                            len += key_len;
                            len += 2;
                            len += value.len();
                        }
                    }
                    if let Some(at) = metainfo.get_all_transients() {
                        for (key, value) in at {
                            let key_len = metainfo::RPC_PREFIX_TRANSIENT.len() + key.len();
                            len += 2;
                            len += key_len;
                            len += 2;
                            len += value.len();
                        }
                    }
                    // IDL service name (ISN) for multi-service routing
                    if let Some(isn) = thrift_cx.idl_service_name() {
                        len += 2; // key length
                        len += HEADER_IDL_SERVICE_NAME.len();
                        len += 2; // value length
                        len += isn.len();
                    }
                }
                Role::Server => {
                    if let Some(at) = metainfo.get_all_backward_transients() {
                        for (key, value) in at {
                            let key_len = metainfo::RPC_PREFIX_BACKWARD.len() + key.len();
                            len += 2;
                            len += key_len;
                            len += 2;
                            len += value.len();
                        }
                    }
                    if thrift_cx.encode_conn_reset() {
                        len += 2;
                        len += "crrst".len();
                        len += 2;
                        len += "1".len();
                    }
                    if let Some(biz_error) = thrift_cx.stats().biz_error() {
                        len += 2;
                        len += TT_HEADER_BIZ_STATUS_KEY.len();
                        len += 2;
                        len += itoa::Buffer::new().format(biz_error.status_code).len();

                        len += 2;
                        len += TT_HEADER_BIZ_MESSAGE_KEY.len();
                        len += 2;
                        len += biz_error.status_message.len();

                        if let Some(extra) = &biz_error.extra {
                            len += 2;
                            len += TT_HEADER_BIZ_EXTRA_KEY.len();
                            len += 2;
                            let extra =
                                sonic_rs::to_string(&extra).expect("encode biz error extra");
                            len += extra.len();
                            thrift_cx
                                .extensions_mut()
                                .insert(BizErrorExtra(extra.into()));
                        }
                    }
                }
            }
        }

        // int KV start
        len += 1;
        // int kv length
        len += 2;

        match role {
            Role::Server => {
                let msg_type: u8 = thrift_cx.msg_type().into();
                len += 2;
                len += 2;
                len += &[msg_type].len();
            }

            Role::Client => {
                // WithHeader
                len += 2;
                len += 2;
                len += "3".len();

                // Config
                let config = thrift_cx.rpc_info().config();
                if let Some(timeout) = config.rpc_timeout() {
                    len += 2;
                    len += 2;
                    len += decimal_len(timeout.as_millis());
                }

                if let Some(timeout) = config.connect_timeout() {
                    len += 2;
                    len += 2;
                    len += decimal_len(timeout.as_millis());
                }

                // Caller
                let caller = thrift_cx.rpc_info().caller();
                let svc = caller.service_name_ref();
                len += 2;
                len += 2;
                len += svc.len();

                // Callee
                let callee = thrift_cx.rpc_info().callee();
                let method = thrift_cx.rpc_info().method();
                len += 2;
                len += 2;
                len += method.len();

                let svc = callee.service_name_ref();
                len += 2;
                len += 2;
                len += svc.len();

                if let Some(addr) = &callee.address {
                    let ip = addr.ip_addr().copied();
                    if ip.is_none() || ip != *cached_ip {
                        dest_address.clear();
                        write!(dest_address, "{addr}").expect("writing to a String cannot fail");
                        *cached_ip = ip;
                    }
                    len += 2;
                    len += 2;
                    len += dest_address.len();
                }
            }
        };

        // write padding
        let overflow = (len - 14) % 4;
        let padding = (4 - overflow) % 4;
        len += padding;
        len
    }))
}

fn decimal_len(value: u128) -> usize {
    value.checked_ilog10().unwrap_or(0) as usize + 1
}

pub(crate) fn decode<Cx: ThriftContext>(
    cx: &mut Cx,
    src: &mut Bytes,
) -> Result<(), ThriftException> {
    metainfo::METAINFO.with(|metainfo| {
            let metainfo = &mut *metainfo.borrow_mut();
            let _magic = src.get_u16();
            let _flags = src.get_u16();
            let _sequence_id = src.get_u32(); // TODO: seq id should be i32?
            let header_size = src.get_u16();
            let protocol_id = src.get_u8();
            if let Ok(protocol_id) = ProtocolId::try_from_primitive(protocol_id) {
                crate::context::fields::set_protocol(cx, protocol_id);
            } else {
                return Err(
                    pilota::thrift::new_protocol_exception(
                        pilota::thrift::ProtocolExceptionKind::BadVersion,
                        format!("unknown protocol id: {protocol_id} in ttheader")
                    )
                );
            }

            let transform_ids_num = src.get_u8();
            let mut _transform_ids = None;
            if transform_ids_num > 0 {
                let _transform_ids_inner = src.split_to(transform_ids_num as usize);
                _transform_ids = Some(_transform_ids_inner);
            }

            #[allow(clippy::mutable_key_type)]
            let mut headers = HashMap::new();
            let role = cx.rpc_info().role();
            let mut from_service = None;
            let mut to_service = None;
            let mut rpc_timeout = None;
            let mut idl_service_name = None;
            let mut _padding_num = 0usize;

            let mut remaining_header_size = (header_size as usize) * 4 - 2 /* protocol_id and transform_ids_num */ - transform_ids_num as usize;

            while remaining_header_size > 0 {
                remaining_header_size -= 1;
                let info_id = src.get_u8();
                match info_id {
                    info::INFO_PADDING => {
                        _padding_num += 1;
                        continue;
                    }
                    info::INFO_KEY_VALUE => {
                        remaining_header_size -= 2;
                        let kv_size = src.get_u16();
                        for _ in 0..kv_size {
                            remaining_header_size -= 2;
                            let key_len = src.get_u16();
                            remaining_header_size -= key_len as usize;
                            let key = src.split_to(key_len as usize);

                            remaining_header_size -= 2;
                            let value_len = src.get_u16();
                            remaining_header_size -= value_len as usize;
                            let value = src.split_to(value_len as usize);

                            let value = unsafe { FastStr::from_bytes_unchecked(value) };
                            if role == Role::Server && key.as_ref() == HEADER_IDL_SERVICE_NAME.as_bytes() {
                                idl_service_name = Some(value);
                            } else {
                                headers.insert(unsafe { FastStr::from_bytes_unchecked(key) }, value);
                            }
                        }
                    }
                    info::INFO_INT_KEY_VALUE => {
                        remaining_header_size -= 2;
                        let kv_size = src.get_u16();

                        for _ in 0..kv_size {
                            remaining_header_size -= 4;
                            let key = src.get_u16();
                            let value_len = src.get_u16() as usize;
                            remaining_header_size -= value_len;
                            match IntMetaKey::try_from(key) {
                                Ok(IntMetaKey::FromService) if role == Role::Server => {
                                    from_service = Some(unsafe { FastStr::from_bytes_unchecked(src.split_to(value_len)) });
                                }
                                Ok(IntMetaKey::ToService) if role == Role::Server => {
                                    to_service = Some(unsafe { FastStr::from_bytes_unchecked(src.split_to(value_len)) });
                                }
                                Ok(IntMetaKey::RPCTimeout) if role == Role::Server => {
                                    let value = src.split_to(value_len);
                                    rpc_timeout = std::str::from_utf8(&value).ok()
                                        .and_then(|v| v.parse().ok())
                                        .map(Duration::from_millis);
                                }
                                Ok(_) => src.advance(value_len),
                                Err(e) => {
                                    let value = src.split_to(value_len);
                                    tracing::debug!("[VOLO] unknown int header key: {}, value: {:?}, error: {}", key, value, e);
                                }
                            }
                        }
                    }

                    info::ACL_TOKEN_KEY_VALUE => {
                        remaining_header_size -= 2;
                        let token_len = src.get_u16();
                        // just ignore token
                        remaining_header_size -= token_len as usize;
                        let _token = src.split_to(token_len as usize);
                    }
                    _ => {
                        let msg = format!("unexpected info id in ttheader: {info_id}");
                        warn!("[VOLO] {}", msg);
                        return Err(new_protocol_exception( pilota::thrift::ProtocolExceptionKind::InvalidData, msg));
                    }
                }
            }

            // Most successful replies have only integer metadata. No response-side
            // state depends on integer fields after protocol validation above.
            if role == Role::Client && headers.is_empty() {
                return Ok(());
            }
            match role {
                Role::Client => {
                    if let Some(ad) = headers.remove(HEADER_TRANS_REMOTE_ADDR) {
                        // if let Some(_host) = ad.split(':').next() {
                            // TODO: get_idc_from_ip and set tag
                        // }
                        let maybe_addr = ad.parse::<SocketAddr>();
                        if let Ok(addr) = maybe_addr {
                            cx.rpc_info_mut().callee_mut().set_address(volo::net::Address::from(addr));
                        }
                    }
                    if headers
                        .remove(HEADER_CONNECTION_READY_TO_RESET)
                        .is_some_and(|value| !value.is_empty())
                    {
                        cx.set_conn_reset_by_ttheader(true);
                    }

                    set_biz_error_header(cx, &mut headers);

                    // Search for backward metainfo.
                    // We are not supposed to use headers, so we can use into_iter to avoid clone.
                    for (k, v) in headers.into_iter() {
                        if k.starts_with(metainfo::RPC_PREFIX_BACKWARD) {
                            metainfo.strip_rpc_prefix_and_set_backward_downstream(k, v);
                        }
                    }
                }
                Role::Server => {
                    // Extract IDL service name (ISN) for multi-service routing
                    if let Some(isn) = idl_service_name {
                        cx.set_idl_service_name(isn);
                    }

                    // Caller
                    if let Some(from_service) = from_service {
                        let caller = cx.rpc_info_mut().caller_mut();
                        caller.set_service_name(from_service);
                        if let Some(ad) = (!headers.is_empty()).then(|| headers.remove(HEADER_TRANS_REMOTE_ADDR)).flatten() {
                            let addr = ad.parse::<SocketAddr>();
                            if let Ok(addr) = addr {
                                caller.set_address(volo::net::Address::from(addr));
                            }
                        }
                    }

                    // Callee
                    if let Some(to_service) = to_service {
                        cx.rpc_info_mut().callee_mut().set_service_name(to_service);
                    }

                    // Config
                    if let Some(rpc_timeout) = rpc_timeout {
                        cx.rpc_info_mut().config_mut().set_rpc_timeout(Some(rpc_timeout));
                    }

                    // Search for forward metainfo.
                    // We are not supposed to use headers, so we can use into_iter to avoid clone.
                    for (k, v) in headers.into_iter() {
                        if k.starts_with(metainfo::RPC_PREFIX_PERSISTENT) {
                            metainfo.strip_rpc_prefix_and_set_persistent(k, v);
                        } else if k.starts_with(metainfo::RPC_PREFIX_TRANSIENT) {
                            metainfo.strip_rpc_prefix_and_set_upstream(k, v);
                        }
                    }
                }
            }
            Ok(())
        })
}

fn set_biz_error_header<Cx: ThriftContext>(
    thrift_cx: &mut Cx,
    headers: &mut HashMap<FastStr, FastStr>,
) {
    let biz_error = BizError {
        status_code: if let Some(biz_status) = headers.remove(TT_HEADER_BIZ_STATUS_KEY) {
            if let Ok(status_code) = biz_status.parse() {
                if status_code == 0 {
                    // align with kitex, 0 means no biz error
                    return;
                }
                status_code
            } else {
                warn!(
                    "[VOLO] \"biz-status\" key found in ttheader, but value is not a valid i32 \
                     string: {}, rpcinfo: {:?}",
                    biz_status,
                    thrift_cx.rpc_info()
                );
                return;
            }
        } else {
            return;
        },
        status_message: headers
            .remove(TT_HEADER_BIZ_MESSAGE_KEY)
            .unwrap_or_default(),
        extra: headers
            .remove(TT_HEADER_BIZ_EXTRA_KEY)
            .and_then(|biz_extra| {
                sonic_rs::from_str(&biz_extra)
                    .map_err(|e| {
                        warn!(
                            "[VOLO] \"biz-extra\" key found in ttheader, but value is not a valid \
                             json string: {}, rpcinfo: {:?}, error: {}",
                            biz_extra,
                            thrift_cx.rpc_info(),
                            e
                        )
                    })
                    .unwrap_or_default()
            }),
    };

    thrift_cx.stats_mut().set_biz_error(biz_error);
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use metainfo::{METAINFO, MetaInfo};
    use pilota::thrift::TMessageType;
    use volo::context::{Context, RpcCx, RpcInfo};

    use super::*;
    use crate::context::{ClientContext, ServerContext, ServerCxInner};

    #[test]
    fn test_idl_service_name_constant() {
        assert_eq!(HEADER_IDL_SERVICE_NAME, "isn");
    }

    #[tokio::test]
    async fn client_header_fields_and_sizes_survive_encoder_reuse() {
        METAINFO.scope(RefCell::new(MetaInfo::default()), async {
            let addresses = vec![
                Some(volo::net::Address::from("127.0.0.1:8080".parse::<SocketAddr>().unwrap())),
                None,
                Some(volo::net::Address::from("[2001:db8::1]:65535".parse::<SocketAddr>().unwrap())),
                Some(volo::net::Address::from(SocketAddr::V6(std::net::SocketAddrV6::new("fe80::1".parse().unwrap(), 80, 0, 3)))),
            ];
            #[cfg(target_family = "unix")]
            let addresses = {
                let mut addresses = addresses;
                for path in ["/tmp/volo-header.sock", ""] {
                    addresses.push(Some(volo::net::Address::from(std::os::unix::net::SocketAddr::from_pathname(path).unwrap())));
                }
                #[cfg(target_os = "linux")]
                addresses.push(Some(volo::net::Address::from(<std::os::unix::net::SocketAddr as std::os::linux::net::SocketAddrExt>::from_abstract_name(b"volo\0\xff").unwrap())));
                addresses
            };
            let timeouts = [
                (None, None),
                (Some(Duration::ZERO), Some(Duration::ZERO)),
                (Some(Duration::from_millis(9)), Some(Duration::from_millis(10))),
                (Some(Duration::from_millis(99)), Some(Duration::from_millis(100))),
                (Some(Duration::MAX), Some(Duration::MAX)),
            ];
            let (mut encoder, _) = MakeTTHeaderCodec::new(super::super::framed::MakeFramedCodec::new(super::super::thrift::MakeThriftCodec::default())).make_codec();
            for address in addresses {
                for (rpc_timeout, connect_timeout) in timeouts {
                    let mut cx = ClientContext::new(1, RpcInfo::with_role(Role::Client), TMessageType::Call);
                    cx.rpc_info_mut().set_method("Unary".into());
                    cx.rpc_info_mut().callee_mut().set_service_name("Echo".into());
                    cx.rpc_info_mut().callee_mut().address = address.clone();
                    cx.rpc_info_mut().config_mut().set_rpc_timeout(rpc_timeout);
                    cx.rpc_info_mut().config_mut().set_connect_timeout(connect_timeout);
                    cx.rpc_info_mut().config_mut().set_unsafe_codec(Some(cfg!(feature = "unsafe-codec")));
                    let msg = ThriftMessage::mk_client_msg(&cx, Bytes::from_static(&[0]));
                    let (real_size, malloc_size) = encoder.size(&mut cx, &msg).unwrap();
                    let mut linked = LinkedBytes::new();
                    linked.reserve(malloc_size);
                    encoder.encode(&mut cx, &mut linked, msg).unwrap();
                    let mut wire = linked.bytes_mut().clone().freeze();
                    assert_eq!(wire.len(), real_size);
                    assert_eq!(wire.get_u32() as usize + 4, real_size);
                    assert_eq!(wire.get_u16(), TT_HEADER_MAGIC);
                    assert_eq!(wire.get_u16(), 0);
                    assert_eq!(wire.get_i32(), 1);
                    let header_len = wire.get_u16() as usize * 4;
                    let mut header = wire.split_to(header_len);
                    assert_eq!(header.get_u8(), 0);
                    assert_eq!(header.get_u8(), 0);
                    assert_eq!(header.get_u8(), info::INFO_INT_KEY_VALUE);
                    let mut actual = Vec::new();
                    for _ in 0..header.get_u16() {
                        let key = header.get_u16();
                        let len = header.get_u16() as usize;
                        actual.push((key, header.split_to(len).to_vec()));
                    }
                    let mut expected = vec![(16, b"3".to_vec())];
                    if let Some(t) = rpc_timeout { expected.push((12, t.as_millis().to_string().into_bytes())); }
                    if let Some(t) = connect_timeout { expected.push((17, t.as_millis().to_string().into_bytes())); }
                    expected.extend([(3, Vec::new()), (9, b"Unary".to_vec()), (6, b"Echo".to_vec())]);
                    if let Some(a) = &address { expected.push((11, a.to_string().into_bytes())); }
                    assert_eq!(actual, expected);
                    assert!(header.iter().all(|b| *b == 0));
                    assert_eq!(wire.get_u32() as usize, wire.len());
                }
            }
        }).await;
    }

    /// Regression test: when a biz error is the only string KV content, `encode_size` used to
    /// skip the whole string KV section (it only looked at backward metainfo and connection
    /// reset), under-reporting the size that `encode` then wrote.
    #[tokio::test]
    async fn encode_size_counts_biz_error_headers_on_their_own() {
        METAINFO
            .scope(RefCell::new(MetaInfo::default()), async {
                for with_extra in [false, true] {
                    let mut cx = ServerContext(RpcCx::new(
                        RpcInfo::with_role(Role::Server),
                        ServerCxInner {
                            msg_type: Some(TMessageType::Exception),
                            ..Default::default()
                        },
                    ));
                    let mut err = BizError::new(500, FastStr::from_static_str("request failed"));
                    if with_extra {
                        let mut extra = ahash::AHashMap::default();
                        extra.insert(FastStr::from_static_str("k"), FastStr::from_static_str("v"));
                        err.extra = Some(extra);
                    }
                    cx.stats_mut().set_biz_error(err);

                    let mut dest_address = String::new();
                    let size = encode_size(&mut cx, &mut dest_address, &mut None).unwrap();
                    let mut dst = BytesMut::new();
                    encode(&mut cx, &mut dst, 0, &dest_address).unwrap();
                    assert_eq!(size, dst.len(), "with_extra = {with_extra}");

                    // The header must still carry the biz error to the client.
                    let mut bytes = dst.freeze();
                    let _len = bytes.get_u32();
                    let mut client =
                        ClientContext::new(1, RpcInfo::with_role(Role::Client), TMessageType::Call);
                    decode(&mut client, &mut bytes).unwrap();
                    assert!(bytes.is_empty());
                    let biz = client
                        .stats()
                        .biz_error()
                        .as_ref()
                        .expect("biz error decoded");
                    assert_eq!(biz.status_code, 500);
                    assert_eq!(biz.status_message.as_str(), "request failed");
                    assert_eq!(
                        biz.extra
                            .as_ref()
                            .and_then(|e| e.get("k"))
                            .map(|v| v.as_str()),
                        with_extra.then_some("v")
                    );
                }
            })
            .await;
    }
}
