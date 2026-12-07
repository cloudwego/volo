use metainfo::TypeMap;
use volo::context::{Context, ExtensionBuffer};

use crate::{
    codec::default::{
        framed::HasFramed,
        thrift::{ProtocolApacheCompact, ProtocolBinary},
        ttheader::{HasTTHeader, ProtocolId},
    },
    transport::dial::SelectedTransport,
};

#[derive(Default)]
pub(crate) struct Fields {
    framed: bool,
    header: bool,
    binary: bool,
    compact: bool,
    protocol: Option<ProtocolId>,
    selected: Option<SelectedTransport>,
}

impl ExtensionBuffer for Fields {
    fn publish(&mut self, map: &mut TypeMap) {
        if self.framed {
            map.insert(HasFramed);
        }
        if self.header {
            map.insert(HasTTHeader);
        }
        if self.binary {
            map.insert(ProtocolBinary);
        }
        if self.compact {
            map.insert(ProtocolApacheCompact);
        }
        if let Some(protocol) = self.protocol.take() {
            map.insert(protocol);
        }
        if let Some(selected) = self.selected.take() {
            map.insert(selected);
        }
    }
}

macro_rules! marker {
    ($set:ident, $has:ident, $field:ident, $ty:ident) => {
        pub(crate) fn $set(cx: &mut impl Context) {
            let ext = cx.extensions_mut();
            if let Some(fields) = ext.buffer_mut::<Fields>() {
                fields.$field = true;
            } else {
                ext.insert($ty);
            }
        }
        pub(crate) fn $has(cx: &mut impl Context) -> bool {
            let ext = cx.extensions_mut();
            if let Some(fields) = ext.buffer_mut::<Fields>() {
                fields.$field
            } else {
                ext.contains::<$ty>()
            }
        }
    };
}
marker!(set_framed, has_framed, framed, HasFramed);
marker!(set_header, has_header, header, HasTTHeader);
marker!(set_binary, has_binary, binary, ProtocolBinary);
marker!(set_compact, has_compact, compact, ProtocolApacheCompact);

pub(crate) fn set_protocol(cx: &mut impl Context, protocol: ProtocolId) {
    let ext = cx.extensions_mut();
    if let Some(fields) = ext.buffer_mut::<Fields>() {
        fields.protocol = Some(protocol);
    } else {
        ext.insert(protocol);
    }
}
pub(crate) fn protocol(cx: &mut impl Context) -> ProtocolId {
    let ext = cx.extensions_mut();
    if let Some(fields) = ext.buffer_mut::<Fields>() {
        fields.protocol.unwrap_or_default()
    } else {
        ext.get::<ProtocolId>().copied().unwrap_or_default()
    }
}
pub(crate) fn set_selected(cx: &mut impl Context, selected: SelectedTransport) {
    let ext = cx.extensions_mut();
    if let Some(fields) = ext.buffer_mut::<Fields>() {
        fields.selected = Some(selected);
    } else {
        ext.insert(selected);
    }
}
pub(crate) fn take_selected(cx: &mut impl Context) -> Option<SelectedTransport> {
    let ext = cx.extensions_mut();
    if let Some(fields) = ext.buffer_mut::<Fields>() {
        fields.selected.take()
    } else {
        ext.remove::<SelectedTransport>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::context::ServerContext;

    #[test]
    fn extension_readers_see_buffered_fields_and_later_overrides() {
        let mut cx = ServerContext::default();
        let address = volo::net::Address::Ip(([127, 0, 0, 1], 1984).into());
        set_header(&mut cx);
        set_framed(&mut cx);
        set_binary(&mut cx);
        set_compact(&mut cx);
        set_protocol(&mut cx, ProtocolId::Compact);
        set_selected(&mut cx, SelectedTransport::new(address.clone(), 3));
        assert!(cx.extensions().published().is_none());

        std::thread::scope(|scope| {
            for _ in 0..2 {
                scope.spawn(|| {
                    let map = cx.extensions();
                    assert!(map.contains::<HasFramed>());
                    assert!(map.contains::<HasTTHeader>());
                    assert!(map.contains::<ProtocolBinary>());
                    assert!(map.contains::<ProtocolApacheCompact>());
                    assert!(matches!(map.get::<ProtocolId>(), Some(ProtocolId::Compact)));
                    let selected = map.get::<SelectedTransport>().unwrap();
                    assert_eq!(selected.address(), &address);
                    assert_eq!(selected.attempt(), 3);
                });
            }
        });

        cx.extensions_mut().remove::<HasFramed>();
        cx.extensions_mut().insert(ProtocolId::Protobuf);
        assert!(!has_framed(&mut cx));
        assert!(matches!(protocol(&mut cx), ProtocolId::Protobuf));
        assert_eq!(take_selected(&mut cx).unwrap().attempt(), 3);
        assert!(cx.extensions().get::<SelectedTransport>().is_none());

        cx.reset(Default::default());
        assert!(cx.extensions().published().is_none());
        assert!(!has_header(&mut cx));
        assert!(!has_compact(&mut cx));
        assert!(matches!(protocol(&mut cx), ProtocolId::Binary));
    }

    #[test]
    fn clear_drops_unpublished_fields_and_keeps_user_extensions_visible() {
        let mut cx = ServerContext::default();
        set_header(&mut cx);
        set_protocol(&mut cx, ProtocolId::Compact);
        cx.extensions_mut().clear();
        assert!(!has_header(&mut cx));
        assert!(matches!(protocol(&mut cx), ProtocolId::Binary));
        cx.extensions_mut().insert(29_u32);
        set_framed(&mut cx);
        assert_eq!(cx.extensions().get::<u32>(), Some(&29));
        assert!(cx.extensions().contains::<HasFramed>());
        cx.reset(Default::default());
        assert!(cx.extensions().get::<u32>().is_none());
    }
}
