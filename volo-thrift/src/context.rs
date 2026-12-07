use std::time::{Duration, SystemTime};

use chrono::{DateTime, Local};
use paste::paste;
use pilota::thrift::TMessageIdentifier;
use volo::{
    FastStr,
    context::{Context, Reusable, Role, RpcCx, RpcInfo},
    newtype_impl_context,
};

use crate::{BizError, client::CallOpt, protocol::TMessageType};

macro_rules! stat_impl {
    ($t: ident) => {
        paste! {
            /// This is unstable now and may be changed in the future.
            #[inline]
            pub fn $t(&self) -> Option<DateTime<Local>> {
                self.$t.map(DateTime::<Local>::from)
            }

            /// This is unstable now and may be changed in the future.
            #[doc(hidden)]
            #[inline]
            pub fn [<set_$t>](&mut self, t: DateTime<Local>) {
                self.$t = Some(t.into())
            }

            /// This is unstable now and may be changed in the future.
            #[inline]
            pub fn [<record_ $t>](&mut self) {
                self.$t = Some(SystemTime::now())
            }
        }
    };
}

#[derive(Default, Clone, Debug, Copy)]
pub struct ServerTransportInfo {
    conn_reset: bool,
}

impl ServerTransportInfo {
    #[inline]
    pub fn is_conn_reset(&self) -> bool {
        self.conn_reset
    }

    #[inline]
    pub fn set_conn_reset(&mut self, reset: bool) {
        self.conn_reset = reset
    }

    #[inline]
    pub fn reset(&mut self) {
        *self = Self { ..Self::default() }
    }
}

/// This is unstable now and may be changed in the future.
#[derive(Debug, Default, Clone)]
pub struct CommonStats {
    // if there's a length-prefixed transport, we can get the read time
    read_start_at: Option<SystemTime>,
    read_end_at: Option<SystemTime>,

    decode_start_at: Option<SystemTime>,
    decode_end_at: Option<SystemTime>,
    encode_start_at: Option<SystemTime>,
    encode_end_at: Option<SystemTime>,
    write_start_at: Option<SystemTime>,
    write_end_at: Option<SystemTime>,

    // size
    read_size: Option<usize>, /* only applicable to length-prefixed transport such as TTHeader
                               * and Framed */
    write_size: Option<usize>,

    // biz error
    biz_error: Option<BizError>,
}

impl CommonStats {
    stat_impl!(read_start_at);
    stat_impl!(read_end_at);
    stat_impl!(decode_start_at);
    stat_impl!(decode_end_at);
    stat_impl!(encode_start_at);
    stat_impl!(encode_end_at);
    stat_impl!(write_start_at);
    stat_impl!(write_end_at);

    /// Record the end of encoding and the start of writing with a single clock
    /// read; the codec performs both at the same point.
    #[doc(hidden)]
    #[inline]
    pub fn record_encode_end_write_start(&mut self) {
        let now = SystemTime::now();
        self.encode_end_at = Some(now);
        self.write_start_at = Some(now);
    }

    /// Record the start of decoding and of reading the message body with a
    /// single clock read; the decoder performs both at the same point.
    #[doc(hidden)]
    #[inline]
    pub fn record_decode_start_read_start(&mut self) {
        let now = SystemTime::now();
        self.decode_start_at = Some(now);
        self.read_start_at = Some(now);
    }

    #[inline]
    pub fn read_size(&self) -> Option<usize> {
        self.read_size
    }

    #[inline]
    pub fn set_read_size(&mut self, size: usize) {
        self.read_size = Some(size)
    }

    #[inline]
    pub fn write_size(&self) -> Option<usize> {
        self.write_size
    }

    #[inline]
    pub fn set_write_size(&mut self, size: usize) {
        self.write_size = Some(size)
    }

    #[doc(hidden)]
    #[inline]
    pub fn biz_error(&self) -> &Option<BizError> {
        &self.biz_error
    }

    #[doc(hidden)]
    #[inline]
    pub fn set_biz_error(&mut self, biz_error: BizError) {
        self.biz_error = Some(biz_error);
    }

    #[inline]
    pub fn reset(&mut self) {
        *self = Self { ..Self::default() }
    }
}

/// This is unstable now and may be changed in the future.
#[derive(Debug, Default, Clone)]
pub struct ServerStats {
    process_start_at: Option<SystemTime>,
    process_end_at: Option<SystemTime>,
}

impl ServerStats {
    stat_impl!(process_start_at);
    stat_impl!(process_end_at);

    #[inline]
    pub fn reset(&mut self) {
        self.process_start_at = None;
        self.process_end_at = None;
    }
}

/// This is unstable now and may be changed in the future.
#[derive(Debug, Default, Clone)]
pub struct ClientStats {
    make_transport_start_at: Option<SystemTime>,
    make_transport_end_at: Option<SystemTime>,
}

impl ClientStats {
    stat_impl!(make_transport_start_at);
    stat_impl!(make_transport_end_at);

    #[inline]
    pub fn reset(&mut self) {
        self.make_transport_start_at = None;
        self.make_transport_end_at = None;
    }
}

#[derive(Default, Clone, Debug)]
pub struct PooledTransport {
    pub should_reuse: bool,
}

impl PooledTransport {
    #[inline]
    pub fn set_reuse(&mut self, should_reuse: bool) {
        if !self.should_reuse && should_reuse {
            panic!("cannot reuse a transport which should_reuse is false");
        }
        self.should_reuse = should_reuse;
    }
}

#[derive(Debug, Clone)]
pub struct ClientCxInner {
    pub seq_id: i32,
    pub message_type: TMessageType,
    pub transport: PooledTransport,
    /// The IDL service name to send via TTHeader `isn` field, used for multi-service routing.
    pub idl_service_name: Option<FastStr>,
    /// This is unstable now and may be changed in the future.
    pub stats: ClientStats,
    /// This is unstable now and may be changed in the future.
    pub common_stats: CommonStats,
}

#[derive(Debug, Clone, Default)]
pub struct ServerCxInner {
    pub(crate) unframed: bool,
    pub seq_id: Option<i32>,
    pub req_msg_type: Option<TMessageType>,
    pub msg_type: Option<TMessageType>,
    pub transport: ServerTransportInfo,
    /// The IDL service name from TTHeader `isn` field, used for multi-service routing.
    pub idl_service_name: Option<FastStr>,
    /// This is unstable now and may be changed in the future.
    pub stats: ServerStats,
    /// This is unstable now and may be changed in the future.
    pub common_stats: CommonStats,
}

#[derive(Debug)]
pub struct ClientContext(
    pub(crate) Box<RpcCx<ClientCxInner, Config>>,
    pub(crate) crate::client::future_storage::FutureStorage,
);

newtype_impl_context!(ClientContext, Config, 0);

impl ClientContext {
    #[inline]
    pub fn new(seq_id: i32, ri: RpcInfo<Config>, msg_type: TMessageType) -> Self {
        Self(
            Box::new(
                RpcCx::new(
                    ri,
                    ClientCxInner {
                        seq_id,
                        message_type: msg_type,
                        transport: PooledTransport { should_reuse: true },
                        idl_service_name: None,
                        stats: ClientStats::default(),
                        common_stats: CommonStats::default(),
                    },
                )
                .with_extension_buffer::<fields::Fields>(),
            ),
            Default::default(),
        )
    }

    #[inline]
    pub fn reset(&mut self, seq_id: i32, msg_type: TMessageType) {
        self.seq_id = seq_id;
        self.message_type = msg_type;
        self.transport.should_reuse = true;
        self.idl_service_name = None;
        self.stats.reset();
        self.common_stats.reset();
        self.0.rpc_info.clear();
        self.0.extensions.clear();
    }
}

impl std::ops::Deref for ClientContext {
    type Target = RpcCx<ClientCxInner, Config>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ClientContext {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

thread_local! {
    #[doc(hidden)]
    /// This should only be used in the generated code.
    pub static CLIENT_CONTEXT_CACHE: std::cell::RefCell<Vec<ClientContext>> = std::cell::RefCell::new(Vec::with_capacity(128));
}

#[derive(Debug)]
pub struct ServerContext(pub(crate) RpcCx<ServerCxInner, Config>);

impl Default for ServerContext {
    #[inline]
    fn default() -> Self {
        Self(
            RpcCx::new(RpcInfo::with_role(Role::Server), ServerCxInner::default())
                .with_extension_buffer::<fields::Fields>(),
        )
    }
}

newtype_impl_context!(ServerContext, Config, 0);

/// Whether the codec recorded the Apache Compact protocol for this request.
///
/// Reads the buffered protocol fields without publishing the extension map,
/// so multi-service dispatch does not materialize it on every request.
#[doc(hidden)]
#[inline]
pub fn protocol_is_compact(cx: &mut impl Context) -> bool {
    fields::has_compact(cx)
}

impl std::ops::Deref for ServerContext {
    type Target = RpcCx<ServerCxInner, Config>;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for ServerContext {
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

pub trait ThriftContext: volo::context::Context<Config = Config> + Send + 'static {
    #[doc(hidden)]
    fn set_unframed(&mut self) {}

    fn encode_conn_reset(&self) -> bool;
    fn set_conn_reset_by_ttheader(&mut self, reset: bool);
    fn handle_decoded_msg_ident(&mut self, ident: &TMessageIdentifier);
    fn seq_id(&self) -> i32;
    fn msg_type(&self) -> TMessageType;
    /// This is unstable now and may be changed in the future.
    #[doc(hidden)]
    fn stats(&self) -> &CommonStats;
    /// This is unstable now and may be changed in the future.
    #[doc(hidden)]
    fn stats_mut(&mut self) -> &mut CommonStats;

    /// Gets the IDL service name from TTHeader `isn` field.
    /// Used for multi-service routing.
    fn idl_service_name(&self) -> Option<&FastStr>;

    /// Sets the IDL service name from TTHeader `isn` field.
    /// Used for multi-service routing.
    fn set_idl_service_name(&mut self, _name: FastStr);
}

impl ThriftContext for ClientContext {
    #[inline]
    fn encode_conn_reset(&self) -> bool {
        false
    }

    #[inline]
    fn set_conn_reset_by_ttheader(&mut self, reset: bool) {
        self.transport.set_reuse(!reset);
    }

    #[inline]
    fn handle_decoded_msg_ident(&mut self, _ident: &TMessageIdentifier) {}

    #[inline]
    fn seq_id(&self) -> i32 {
        self.seq_id
    }

    #[inline]
    fn msg_type(&self) -> TMessageType {
        self.message_type
    }

    #[inline]
    fn stats(&self) -> &CommonStats {
        &self.common_stats
    }

    #[inline]
    fn stats_mut(&mut self) -> &mut CommonStats {
        &mut self.common_stats
    }

    #[inline]
    fn idl_service_name(&self) -> Option<&FastStr> {
        self.idl_service_name.as_ref()
    }

    #[inline]
    fn set_idl_service_name(&mut self, name: FastStr) {
        self.idl_service_name = Some(name);
    }
}

impl ThriftContext for ServerContext {
    fn set_unframed(&mut self) {
        self.unframed = true;
    }

    #[inline]
    fn encode_conn_reset(&self) -> bool {
        self.transport.is_conn_reset()
    }

    #[inline]
    fn set_conn_reset_by_ttheader(&mut self, reset: bool) {
        self.transport.set_conn_reset(reset)
    }

    #[inline]
    fn handle_decoded_msg_ident(&mut self, ident: &TMessageIdentifier) {
        self.seq_id = Some(ident.sequence_number);
        self.req_msg_type = Some(ident.message_type);
        self.rpc_info_mut().set_method(ident.name.clone());
    }

    #[inline]
    fn seq_id(&self) -> i32 {
        self.seq_id.unwrap_or(0)
    }

    #[inline]
    fn msg_type(&self) -> TMessageType {
        self.msg_type.expect("`msg_type` should be set.")
    }

    #[inline]
    fn stats(&self) -> &CommonStats {
        &self.common_stats
    }

    #[inline]
    fn stats_mut(&mut self) -> &mut CommonStats {
        &mut self.common_stats
    }

    #[inline]
    fn idl_service_name(&self) -> Option<&FastStr> {
        self.idl_service_name.as_ref()
    }

    #[inline]
    fn set_idl_service_name(&mut self, name: FastStr) {
        self.idl_service_name = Some(name);
    }
}

const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(1);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_millis(50);
const DEFAULT_READ_WRITE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Default, Clone, Copy)]
pub struct Config {
    pub(crate) unsafe_codec: Option<bool>,
    rpc_timeout: Option<Duration>,
    connect_timeout: Option<Duration>,
    read_write_timeout: Option<Duration>,
}

impl Config {
    /// Whether to use the optional optimized Binary codec (enabled by default with `unsafe-codec`).
    pub fn unsafe_codec(&self) -> bool {
        cfg!(feature = "unsafe-codec") && self.unsafe_codec.unwrap_or(true)
    }

    pub fn set_unsafe_codec(&mut self, enabled: Option<bool>) {
        self.unsafe_codec = enabled;
    }

    #[inline]
    pub fn new() -> Self {
        Self {
            rpc_timeout: None,
            unsafe_codec: None,
            connect_timeout: None,
            read_write_timeout: None,
        }
    }

    #[inline]
    pub fn rpc_timeout(&self) -> Option<Duration> {
        self.rpc_timeout
    }

    /// Sets the rpc timeout.
    ///
    /// This can be set both by the client builder and the CallOpt.
    #[inline]
    pub fn set_rpc_timeout(&mut self, rpc_timeout: Option<Duration>) {
        self.rpc_timeout = rpc_timeout;
    }

    #[inline]
    pub fn rpc_timeout_or_default(&self) -> Duration {
        self.rpc_timeout.unwrap_or(DEFAULT_RPC_TIMEOUT)
    }

    #[inline]
    pub fn connect_timeout(&self) -> Option<Duration> {
        self.connect_timeout
    }

    #[inline]
    pub fn connect_timeout_or_default(&self) -> Duration {
        self.connect_timeout.unwrap_or(DEFAULT_CONNECT_TIMEOUT)
    }

    /// Sets the connect timeout.
    #[inline]
    pub fn set_connect_timeout(&mut self, timeout: Option<Duration>) {
        self.connect_timeout = timeout;
    }

    #[inline]
    pub fn read_write_timeout(&self) -> Option<Duration> {
        self.read_write_timeout
    }

    #[inline]
    pub fn read_write_timeout_or_default(&self) -> Duration {
        self.read_write_timeout
            .unwrap_or(DEFAULT_READ_WRITE_TIMEOUT)
    }

    #[inline]
    /// Sets the read write timeout(a.k.a. IO timeout).
    pub(crate) fn set_read_write_timeout(&mut self, timeout: Option<Duration>) {
        self.read_write_timeout = timeout;
    }

    #[inline]
    pub fn merge(&mut self, other: Self) {
        if other.unsafe_codec.is_some() {
            self.unsafe_codec = other.unsafe_codec;
        }
        if let Some(t) = other.rpc_timeout {
            self.rpc_timeout = Some(t);
        }
        if let Some(t) = other.connect_timeout {
            self.connect_timeout = Some(t);
        }
        if let Some(t) = other.read_write_timeout {
            self.read_write_timeout = Some(t);
        }
    }
}

impl Reusable for Config {
    fn clear(&mut self) {
        self.rpc_timeout = None;
        self.unsafe_codec = None;
        self.connect_timeout = None;
        self.read_write_timeout = None;
    }
}

impl ::volo::client::Apply<ClientContext> for CallOpt {
    type Error = crate::ClientError;

    fn rpc_timeout(&self) -> Option<Duration> {
        self.config.rpc_timeout()
    }

    #[inline]
    fn apply(self, cx: &mut ClientContext) -> Result<(), Self::Error> {
        let caller = cx.rpc_info.caller_mut();
        if !self.caller_faststr_tags.is_empty() {
            caller.faststr_tags.extend(self.caller_faststr_tags);
        }
        if !self.caller_tags.is_empty() {
            caller.tags.extend(self.caller_tags);
        }

        let callee = cx.rpc_info.callee_mut();
        if !self.callee_faststr_tags.is_empty() {
            callee.faststr_tags.extend(self.callee_faststr_tags);
        }
        if !self.callee_tags.is_empty() {
            callee.tags.extend(self.callee_tags);
        }
        if let Some(addr) = self.address {
            callee.set_address(addr);
        }
        cx.rpc_info.config_mut().merge(self.config);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Role, RpcInfo};
    use crate::context::ClientContext;

    #[test]
    fn test_rpcinfo() {
        let ri = &ClientContext::new(
            1,
            RpcInfo::with_role(Role::Client),
            pilota::thrift::TMessageType::Call,
        )
        .rpc_info;
        println!("{ri:?}");
    }
}

#[cfg(test)]
mod codec_config_tests {
    use super::*;

    #[test]
    fn codec_default_survives_merge_and_explicit_disable_until_context_reuse() {
        let mut config = Config::default();
        assert_eq!(config.unsafe_codec(), cfg!(feature = "unsafe-codec"));
        let mut disabled = Config::default();
        disabled.set_unsafe_codec(Some(false));
        config.merge(disabled);
        config.merge(Config::default());
        assert!(!config.unsafe_codec());
        config.clear();
        assert_eq!(config.unsafe_codec(), cfg!(feature = "unsafe-codec"));
        config.set_unsafe_codec(Some(true));
        assert_eq!(config.unsafe_codec(), cfg!(feature = "unsafe-codec"));
        config.set_unsafe_codec(Some(false));
        config.set_unsafe_codec(None);
        assert_eq!(config.unsafe_codec(), cfg!(feature = "unsafe-codec"));
    }
}

pub(crate) mod fields;
