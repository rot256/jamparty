//! A PDF delta is one Zstandard frame using the previous PDF as its
//! prefix, or empty when the PDF is unchanged. Both ends hash the PDF.

use blake3::Hash;
use bytes::Bytes;
use zstd_safe::{CCtx, CParameter, DCtx, find_frame_compressed_size, get_frame_content_size};

/// Matches the browser viewer. Larger downloads still stream normally.
pub(crate) const MAX_BYTES: usize = 128 * 1024 * 1024;
/// Leave room for the base header and the longer HTTP status line.
const MIN_SAVING: usize = 128;

/// The hash and the immutable bytes it identifies stay together even if
/// another request updates the cache while a transfer is in progress.
#[derive(Clone)]
pub(crate) struct Snapshot {
    hash: Hash,
    bytes: Bytes,
}

impl Snapshot {
    pub(crate) fn new(bytes: Bytes) -> Self {
        Self {
            hash: blake3::hash(&bytes),
            bytes,
        }
    }

    pub(crate) fn hash(&self) -> Hash {
        self.hash
    }

    pub(crate) fn bytes(&self) -> &Bytes {
        &self.bytes
    }

    /// Fall back to the full file if the frame cannot fit at a saving.
    pub(crate) fn patch_to(&self, target: &Self) -> Option<Bytes> {
        let capacity = target.bytes.len().checked_sub(MIN_SAVING)?;
        if self.hash == target.hash {
            return Some(Bytes::new());
        }
        let mut frame = Vec::with_capacity(capacity);
        let mut encoder = CCtx::try_create()?;
        // Keep the entire prefix in reach, even near the end of the file.
        let window = (self.bytes.len() + target.bytes.len()).next_power_of_two();
        encoder
            .set_parameter(CParameter::WindowLog(window.ilog2().max(10)))
            .ok()?;
        // A wide window alone does not index the whole prefix. On large
        // PDFs the default matcher misses most unchanged page streams.
        if self.bytes.len() > 1024 * 1024 {
            encoder
                .set_parameter(CParameter::EnableLongDistanceMatching(true))
                .ok()?;
        }
        encoder.ref_prefix(&self.bytes).ok()?;
        encoder.compress2(&mut frame, &target.bytes).ok()?;
        Some(Bytes::from(frame))
    }

    /// Bound the output before allocating it and reject partial or
    /// concatenated frames. The caller still has to verify the target.
    pub(crate) fn apply(&self, frame: &[u8]) -> Option<Bytes> {
        if frame.is_empty() {
            return Some(self.bytes.clone());
        }
        let size = usize::try_from(get_frame_content_size(frame).ok()??).ok()?;
        if size > MAX_BYTES || find_frame_compressed_size(frame).ok()? != frame.len() {
            return None;
        }
        let mut output = Vec::with_capacity(size);
        let mut decoder = DCtx::try_create()?;
        decoder.ref_prefix(&self.bytes).ok()?;
        decoder.decompress(&mut output, frame).ok()?;
        (output.len() == size).then(|| Bytes::from(output))
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use zstd_safe::{CCtx, CParameter};

    use crate::protocol::pdf::{MAX_BYTES, Snapshot};

    /// Opaque bytes need the prefix to compress, as do the compressed
    /// page streams in a PDF.
    fn opaque(seed: &[u8], len: usize) -> Bytes {
        let mut data = vec![0; len];
        blake3::Hasher::new()
            .update(seed)
            .finalize_xof()
            .fill(&mut data);
        Bytes::from(data)
    }

    #[test]
    fn a_small_edit_can_shift_the_rest_of_the_file() {
        let original = opaque(b"original", 256 * 1024);
        let base = Snapshot::new(original.clone());
        let (first, rest) = original.split_at(2048);
        let target = Snapshot::new(Bytes::from([first, b"insert", rest].concat()));
        for pdf in [&target, &base] {
            let patch = base.patch_to(pdf).unwrap();
            assert!(patch.len() < 1024, "{} bytes", patch.len());
            assert_eq!(base.apply(&patch).unwrap(), *pdf.bytes());
        }
        assert!(
            base.patch_to(&Snapshot::new(opaque(b"replacement", original.len())))
                .is_none()
        );
        assert!(base.patch_to(&Snapshot::new(Bytes::new())).is_none());
    }

    #[test]
    fn a_large_pdf_can_reuse_pages_from_the_start_of_the_prefix() {
        let base = Snapshot::new(opaque(b"page streams", 4 * 1024 * 1024));
        let mut edited = base.bytes().to_vec();
        for byte in edited.iter_mut().step_by(64 * 1024) {
            *byte ^= 1;
        }
        let target = Snapshot::new(Bytes::from(edited));
        let patch = base.patch_to(&target).unwrap();
        assert!(patch.len() < target.bytes().len() / 100);
        assert_eq!(base.apply(&patch).unwrap(), *target.bytes());
    }

    #[test]
    fn a_patch_is_one_bounded_frame_with_a_known_output_size() {
        let base = Snapshot::new(opaque(b"base", 4096));
        let patch = base
            .patch_to(&Snapshot::new(Bytes::from(vec![42; 4096])))
            .unwrap();
        assert!(base.apply(b"garbage").is_none());
        assert!(base.apply(&patch.slice(..patch.len() - 1)).is_none());
        assert!(base.apply(&[patch.as_ref(), &patch].concat()).is_none());

        let mut encoder = CCtx::create();
        encoder
            .set_parameter(CParameter::ContentSizeFlag(false))
            .unwrap();
        let mut unknown_size = Vec::with_capacity(100);
        encoder.compress2(&mut unknown_size, b"pdf").unwrap();
        assert!(base.apply(&unknown_size).is_none());

        // Single segment with a four-byte content size and a final empty block.
        let mut oversized = vec![0x28, 0xb5, 0x2f, 0xfd, 0xa0];
        oversized.extend(((MAX_BYTES + 1) as u32).to_le_bytes());
        oversized.extend([1, 0, 0]);
        assert_eq!(
            zstd_safe::get_frame_content_size(&oversized).unwrap(),
            Some(MAX_BYTES as u64 + 1)
        );
        assert!(base.apply(&oversized).is_none());
    }
}
