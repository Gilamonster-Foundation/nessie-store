//! A blob store as the library's node store.

use content_addressable::ContentId;
use content_addressable::store::{AddressedBytes, NodeStore, StoreError, StoreOperation};
use nessie_backend_core::{BackendError, CasBackend, Digest, DigestAlgo};
use std::io::Read as _;

/// The blob that holds the content an id names.
///
/// A node id and a file id both carry the BLAKE3 hash of the bytes they name,
/// which is what a blob is filed under. So either finds its bytes directly.
#[must_use]
pub fn digest(blake3: [u8; 32]) -> Digest {
    let mut multihash = vec![DigestAlgo::Blake3.multicodec(), 32];
    multihash.extend_from_slice(&blake3);
    Digest::from_multihash_bytes(&multihash).expect("32 bytes are a BLAKE3 digest")
}

/// A [`NodeStore`] over any blob store. It adds no state of its own.
#[derive(Clone, Copy)]
pub struct Nodes<'a>(pub &'a dyn CasBackend);

fn failed(
    operation: StoreOperation,
    source: impl std::error::Error + Send + Sync + 'static,
) -> StoreError {
    StoreError::Backend {
        operation,
        source: Box::new(source),
    }
}

impl NodeStore for Nodes<'_> {
    fn get_unverified(&self, id: &ContentId) -> Result<Vec<u8>, StoreError> {
        let mut blob = match self.0.get(&digest(id.digest_bytes())) {
            Ok(blob) => blob,
            Err(BackendError::BlobNotFound(_)) => return Err(StoreError::NotFound(*id)),
            Err(e) => return Err(failed(StoreOperation::Get, e)),
        };
        let mut bytes = Vec::new();
        blob.read_to_end(&mut bytes)
            .map_err(|e| failed(StoreOperation::Get, e))?;
        Ok(bytes)
    }

    fn insert(&mut self, item: AddressedBytes<'_>) -> Result<(), StoreError> {
        self.0
            .put_keyed(&digest(item.id().digest_bytes()), &mut item.bytes())
            .map_err(|e| failed(StoreOperation::Insert, e))
    }
}
