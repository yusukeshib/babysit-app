//! An image as components see it: opaque, with its size and type. The
//! pixels are the app's and never in Luau.

use std::any::Any;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A handle to an image the app decoded. In the JSON of a node it is its
/// number, which means the image only while a handle to it is kept.
#[derive(Clone)]
pub struct Picture(Arc<Inner>);

struct Inner {
    id: u64,
    mime: String,
    size: Option<(f32, f32)>,
    data: Arc<dyn Any + Send + Sync>,
}

static KNOWN: LazyLock<Mutex<HashMap<u64, Weak<Inner>>>> = LazyLock::new(Mutex::default);

impl Drop for Inner {
    fn drop(&mut self) {
        let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
        known.remove(&self.id);
    }
}

impl Picture {
    /// An image of type `mime`, `size` in pixels when it is known; `data`
    /// is what the app draws.
    pub fn new(
        mime: impl Into<String>,
        size: Option<(f32, f32)>,
        data: Arc<dyn Any + Send + Sync>,
    ) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let inner = Arc::new(Inner {
            id,
            mime: mime.into(),
            size,
            data,
        });
        let mut known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
        known.insert(id, Arc::downgrade(&inner));
        Self(inner)
    }

    pub fn mime(&self) -> &str {
        &self.0.mime
    }

    /// Its width and height in pixels, when its header could be read.
    pub fn size(&self) -> Option<(f32, f32)> {
        self.0.size
    }

    pub fn data(&self) -> &Arc<dyn Any + Send + Sync> {
        &self.0.data
    }
}

impl PartialEq for Picture {
    fn eq(&self, other: &Self) -> bool {
        self.0.id == other.0.id
    }
}

impl std::fmt::Debug for Picture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Inner { id, mime, size, .. } = &*self.0;
        write!(f, "Picture({id}, {mime}, {size:?})")
    }
}

impl Serialize for Picture {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u64(self.0.id)
    }
}

impl<'de> Deserialize<'de> for Picture {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        // A missing value is still told as missing.
        let id = u64::deserialize(d).map_err(|e: D::Error| {
            if e.to_string().starts_with("invalid type") {
                serde::de::Error::custom("must be an image that `images` gave")
            } else {
                e
            }
        })?;
        let known = KNOWN.lock().unwrap_or_else(PoisonError::into_inner);
        let inner = known.get(&id).and_then(Weak::upgrade);
        drop(known);
        inner
            .map(Self)
            .ok_or_else(|| serde::de::Error::custom("no such image"))
    }
}

/// An image of `images`, as its `on_press` gets it: its size in pixels (nil
/// when it cannot be read) and its MIME type. It can be kept in a
/// `ui.state`, not in a `ui.saved`.
#[derive(JsonSchema)]
#[allow(dead_code)]
struct Shape {
    width: Option<f32>,
    height: Option<f32>,
    r#type: String,
}

impl JsonSchema for Picture {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "Image".into()
    }
    fn json_schema(g: &mut schemars::SchemaGenerator) -> schemars::Schema {
        Shape::json_schema(g)
    }
}
