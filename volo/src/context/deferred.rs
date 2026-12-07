use std::{
    any::Any,
    fmt,
    ops::{Deref, DerefMut},
    sync::OnceLock,
};

use metainfo::TypeMap;
use parking_lot::Mutex;

/// Builds the extension map for a protocol when a middleware first inspects it.
#[doc(hidden)]
pub trait ExtensionBuffer: Default + Send + Sync + 'static {
    fn publish(&mut self, map: &mut TypeMap);
}

trait Erased: Send + Sync {
    fn any_mut(&mut self) -> &mut dyn Any;
    fn publish(&mut self, map: &mut TypeMap);
    fn clear(&mut self);
}

impl<T: ExtensionBuffer> Erased for T {
    fn any_mut(&mut self) -> &mut dyn Any {
        self
    }
    fn publish(&mut self, map: &mut TypeMap) {
        ExtensionBuffer::publish(self, map)
    }
    fn clear(&mut self) {
        *self = T::default();
    }
}

struct Pending {
    spare: TypeMap,
    fields: Box<dyn Erased>,
}

struct Buffered {
    ready: OnceLock<TypeMap>,
    pending: Mutex<Pending>,
}

impl Buffered {
    fn publish(&self) -> &TypeMap {
        self.ready.get_or_init(|| {
            let mut pending = self.pending.lock();
            let Pending { spare, fields } = &mut *pending;
            fields.publish(spare);
            std::mem::take(spare)
        })
    }
}

enum Storage {
    Plain(TypeMap),
    Buffered(Box<Buffered>),
}

pub struct Extensions(Storage);

impl Default for Extensions {
    fn default() -> Self {
        Self::from_map(TypeMap::new())
    }
}

impl fmt::Debug for Extensions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Extensions").field(&**self).finish()
    }
}

impl Extensions {
    pub(super) fn from_map(map: TypeMap) -> Self {
        Self(Storage::Plain(map))
    }

    #[doc(hidden)]
    pub fn with_buffer<T: ExtensionBuffer>(self) -> Self {
        match self.0 {
            Storage::Plain(spare) if spare.is_empty() => {
                Self(Storage::Buffered(Box::new(Buffered {
                    ready: Default::default(),
                    pending: Mutex::new(Pending {
                        spare,
                        fields: Box::<T>::default(),
                    }),
                })))
            }
            storage => Self(storage),
        }
    }

    #[doc(hidden)]
    pub fn buffer_mut<T: ExtensionBuffer>(&mut self) -> Option<&mut T> {
        match &mut self.0 {
            Storage::Buffered(b) if b.ready.get().is_none() => {
                b.pending.get_mut().fields.any_mut().downcast_mut()
            }
            _ => None,
        }
    }

    /// Read user-supplied extensions without publishing buffered protocol fields.
    #[doc(hidden)]
    pub fn published(&self) -> Option<&TypeMap> {
        match &self.0 {
            Storage::Plain(m) => Some(m),
            Storage::Buffered(b) => b.ready.get(),
        }
    }

    pub fn clear(&mut self) {
        match &mut self.0 {
            Storage::Plain(m) => m.clear(),
            Storage::Buffered(b) => {
                let pending = b.pending.get_mut();
                if let Some(mut map) = b.ready.take() {
                    map.clear();
                    pending.spare = map;
                }
                pending.fields.clear();
            }
        }
    }
}

impl Deref for Extensions {
    type Target = TypeMap;
    fn deref(&self) -> &TypeMap {
        match &self.0 {
            Storage::Plain(m) => m,
            Storage::Buffered(b) => b.publish(),
        }
    }
}

impl DerefMut for Extensions {
    fn deref_mut(&mut self) -> &mut TypeMap {
        match &mut self.0 {
            Storage::Plain(m) => m,
            Storage::Buffered(b) => {
                b.publish();
                b.ready.get_mut().unwrap()
            }
        }
    }
}
