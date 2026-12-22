use std::pin::Pin;

use futures::Stream;

pub use ace_engine_protocol::types::{SitePackCreationStatus, SitePackImportPhase};

/// A stream of [`SitePackCreationStatus`] events emitted during a site pack
/// import or resync operation.
///
/// This is a type alias for a boxed, pinned, sendable stream.  Callers can
/// use it directly with `StreamExt` combinators or forward it through an IPC channel.
pub type SitePackImportStream<'a> = Pin<Box<dyn Stream<Item = SitePackCreationStatus> + Send + 'a>>;
