//! OpenEXRCore's stateless `ZIP` / `ZIPS` block codec (`internal_zip.c` of OpenEXR v3.5.4).
//!
//! Before zlib compression (at [`libdeflate_nrp::Level::L4`], OpenEXRCore's default), OpenEXR
//! splits a buffer's even-indexed bytes before its odd-indexed bytes and applies a `+128` byte
//! delta predictor ([`deconstruct_bytes`]). Decompression inflates the zlib stream and reverses
//! the predictor and split ([`reconstruct_bytes`]).

use alloc::vec;
use alloc::vec::Vec;

use libdeflate_nrp::Level;

use crate::Error;
use crate::compression::{DEFAULT_LEVEL, compress_buffer, uncompress_buffer};

/// Splits `raw` into even bytes followed by odd bytes and applies OpenEXR's `+128` byte delta
/// predictor (`internal_zip_deconstruct_bytes`).
#[must_use]
pub fn deconstruct_bytes(raw: &[u8]) -> Vec<u8> {
    let mut scratch = Vec::new();
    deconstruct_into(raw, &mut scratch);
    scratch
}

/// Writes `deconstruct_bytes(source)` into `scratch`, reusing its allocation.
pub(crate) fn deconstruct_into(source: &[u8], scratch: &mut Vec<u8>) {
    let count = source.len();
    scratch.clear();
    scratch.resize(count, 0);
    let half = count.div_ceil(2);
    let (evens, odds) = scratch.split_at_mut(half);
    let (pairs, rem) = source.as_chunks::<2>();
    for ((dst_e, dst_o), &[e, o]) in evens.iter_mut().zip(odds.iter_mut()).zip(pairs) {
        *dst_e = e;
        *dst_o = o;
    }
    if let &[last] = rem {
        evens[half - 1] = last;
    }
    for i in (1..count).rev() {
        scratch[i] = scratch[i].wrapping_sub(scratch[i - 1]).wrapping_add(128);
    }
}

/// Reverses OpenEXR's `+128` delta predictor in `predicted` and interleaves the even and odd
/// halves into `out` (`internal_zip_reconstruct_bytes`).
///
/// # Errors
///
/// [`Error::InvalidArgument`] if `predicted.len() != out.len()`.
pub fn reconstruct_bytes(predicted: &mut [u8], out: &mut [u8]) -> Result<(), Error> {
    if predicted.len() != out.len() {
        return Err(Error::InvalidArgument);
    }
    reconstruct_in_place_to_slice(predicted, out);
    Ok(())
}

/// Reverses the `+128` predictor in `source` and interleaves `source` into `out` (which must
/// have the same length as `source`).
pub(crate) fn reconstruct_in_place_to_slice(source: &mut [u8], out: &mut [u8]) {
    let count = source.len();
    for i in 1..count {
        source[i] = source[i - 1].wrapping_add(source[i]).wrapping_sub(128);
    }
    let half = count.div_ceil(2);
    let (evens, odds) = source.split_at(half);
    for (pair, (&e, &o)) in out
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(evens.iter().zip(odds))
    {
        *pair = [e, o];
    }
    if count % 2 == 1 {
        out[count - 1] = evens[half - 1];
    }
}

/// Compresses `raw` with OpenEXRCore's `ZIP` / `ZIPS` pipeline: even/odd byte split, `+128`
/// delta predictor, and [`libdeflate_nrp`] zlib compression at level 4
/// (`internal_exr_apply_zip`).
#[must_use]
pub fn compress(raw: &[u8]) -> Vec<u8> {
    compress_at_level(raw, DEFAULT_LEVEL)
}

/// Compresses `raw` with OpenEXRCore's even/odd byte split + `+128` delta predictor at a
/// chosen [`libdeflate_nrp::Level`].
#[must_use]
pub fn compress_at_level(raw: &[u8], level: Level) -> Vec<u8> {
    let predicted = deconstruct_bytes(raw);
    compress_buffer(level, &predicted)
}

/// Decompresses an OpenEXR `ZIP` / `ZIPS` block `compressed` into `out`
/// (`internal_exr_undo_zip`).
///
/// `out` must have the exact uncompressed byte length of the block. Note that OpenEXR files
/// store incompressible chunks uncompressed (`compressed.len() == out.len()`); this function
/// always expects a zlib-compressed ZIP block.
///
/// # Errors
///
/// - [`Error::CorruptChunk`] if `compressed` is not a valid zlib stream, has trailing bytes, or
///   decompresses to fewer bytes than `out.len()`.
/// - [`Error::OutOfMemory`] if `compressed` decompresses to more bytes than `out` can hold.
pub fn decompress(compressed: &[u8], out: &mut [u8]) -> Result<(), Error> {
    let mut scratch = if out.is_empty() {
        Vec::new()
    } else {
        vec![0u8; out.len()]
    };
    let made = uncompress_buffer(compressed, &mut scratch)?;
    if made != out.len() {
        return Err(Error::CorruptChunk);
    }
    reconstruct_in_place_to_slice(&mut scratch, out);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predictor_and_zip_round_trip_even_odd_and_empty() {
        for len in [0usize, 1, 2, 3, 7, 16, 127, 4096] {
            let raw: Vec<u8> = (0..len)
                .map(|i| ((i / 2 * 3 + (i % 2) * 0x3c) & 0xff) as u8)
                .collect();

            let mut pred = deconstruct_bytes(&raw);
            let mut rebuilt = vec![0u8; len];
            reconstruct_bytes(&mut pred, &mut rebuilt).unwrap();
            assert_eq!(rebuilt, raw, "predictor len {len}");

            let packed = compress(&raw);
            let mut out = vec![0u8; len];
            decompress(&packed, &mut out).unwrap();
            assert_eq!(out, raw, "zip len {len}");
        }
    }

    #[test]
    fn zip_errors_match_openexrcore() {
        let raw = [0x00u8, 0x3c, 0x01, 0x3c, 0x02, 0x3c, 0x03, 0x3c];
        let packed = compress(&raw);

        let mut too_small = [0u8; 4];
        assert_eq!(decompress(&packed, &mut too_small), Err(Error::OutOfMemory));

        let mut too_large = [0u8; 12];
        assert_eq!(
            decompress(&packed, &mut too_large),
            Err(Error::CorruptChunk)
        );

        let mut bad = packed.clone();
        bad[2] ^= 0xff;
        let mut out = [0u8; 8];
        assert_eq!(decompress(&bad, &mut out), Err(Error::CorruptChunk));

        let mut mismatch_pred = [0u8; 3];
        assert_eq!(
            reconstruct_bytes(&mut mismatch_pred, &mut out),
            Err(Error::InvalidArgument)
        );
    }
}
