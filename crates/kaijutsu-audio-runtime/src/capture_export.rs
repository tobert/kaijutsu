//! Immutable kept artifacts and bounded reads for the audio callback.

use std::sync::Arc;

use kaijutsu_cas::ContentHash;

pub(crate) const MAX_ARTIFACT_BYTES: usize = 16 * 1024 * 1024;
const MAX_READ_BYTES: usize = 256 * 1024;

#[derive(Debug)]
pub(crate) struct PreparedCapture {
    bytes: Arc<[u8]>,
    pub(crate) hash: ContentHash,
}

impl PreparedCapture {
    /// Called by the blocking encoder, outside all history and pool locks.
    pub(crate) fn new(bytes: Arc<[u8]>) -> Result<Self, String> {
        if !(1..=MAX_ARTIFACT_BYTES).contains(&bytes.len()) {
            return Err(format!("kept artifact requires 1..={MAX_ARTIFACT_BYTES} bytes; received {}", bytes.len()));
        }
        Ok(Self { hash: ContentHash::from_data(&bytes), bytes })
    }

    pub(crate) fn len(&self) -> usize { self.bytes.len() }

    #[cfg(test)]
    pub(crate) fn as_bytes(&self) -> &[u8] { &self.bytes }

    pub(crate) fn read(&self, offset: usize, length: usize) -> Result<Vec<u8>, String> {
        if !(1..=MAX_READ_BYTES).contains(&length) {
            return Err(format!("keep read length must be 1..={MAX_READ_BYTES} bytes"));
        }
        let end = offset.checked_add(length).ok_or("keep read range overflow")?;
        self.bytes.get(offset..end).map(|range| range.to_vec())
            .ok_or_else(|| "keep read range is outside the artifact".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_reads_reassemble_the_exact_hashed_bytes() {
        let bytes: Arc<[u8]> = (0..MAX_READ_BYTES + 7).map(|i| (i % 251) as u8).collect::<Vec<_>>().into();
        let artifact = PreparedCapture::new(bytes.clone()).unwrap();
        assert_eq!(artifact.hash, ContentHash::from_data(&bytes));
        let mut read = artifact.read(0, MAX_READ_BYTES).unwrap();
        read.extend(artifact.read(MAX_READ_BYTES, 7).unwrap());
        assert_eq!(read.as_slice(), &*bytes);
        for (offset, length) in [(0, 0), (0, MAX_READ_BYTES + 1), (usize::MAX, 1), (bytes.len(), 1), (bytes.len() - 1, 2)] {
            assert!(artifact.read(offset, length).is_err(), "range {offset}+{length}");
        }
    }

    #[test]
    fn empty_and_oversized_artifacts_are_rejected() {
        assert!(PreparedCapture::new(Arc::from(&[][..])).is_err());
        assert!(PreparedCapture::new(vec![0; MAX_ARTIFACT_BYTES + 1].into()).is_err());
    }
}
