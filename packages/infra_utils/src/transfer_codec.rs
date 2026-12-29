//! Transfer-compression primitives for payloads moved over HTTP (or to
//! object storage): `Accept-Encoding` negotiation and precompressed sibling
//! files (`m.glb` → `m.glb.br` / `m.glb.gz`).
//!
//! Like every module in this crate, this is a **policy-free toolbox**.
//! Where the siblings live, which `Content-Type`s get compressed, whether a
//! payload is even worth *requesting* compressed, and how a negotiated
//! encoding maps onto an HTTP response are all *caller* decisions; the one
//! disk-side judgement this module makes on the writer's behalf is the
//! published saving bar (see [`MIN_SAVING_RATIO`]). What this module
//! provides:
//!
//! - [`TransferEncoding`] + [`negotiate_transfer_encoding`] — parse one
//!   `Accept-Encoding` header value into the best supported wire encoding;
//! - [`precompressed_sibling_name`] / [`precompressed_sibling`] — the
//!   sibling path convention and an existence check;
//! - [`write_precompressed_siblings`] — generate both siblings atomically
//!   behind a saving bar, so an incompressible payload never pays disk.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// A negotiated wire encoding for one transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferEncoding {
    Brotli,
    Gzip,
}

impl TransferEncoding {
    /// The `Content-Encoding` header token ("br" / "gzip").
    pub fn header_value(self) -> &'static str {
        match self {
            Self::Brotli => "br",
            Self::Gzip => "gzip",
        }
    }

    /// The conventional precompressed-file suffix (".br" / ".gz").
    pub fn file_suffix(self) -> &'static str {
        match self {
            Self::Brotli => ".br",
            Self::Gzip => ".gz",
        }
    }
}

/// Parse one `Accept-Encoding` header value (e.g.
/// `"gzip, br;q=0.9, identity;q=0"`) into the best supported wire encoding.
///
/// Semantics — deliberately small and testable, everything beyond this stays
/// a caller decision:
///
/// - Entries are comma-separated; tokens are case-insensitive.
/// - A per-entry `q` parameter is parsed as [`f32`] (missing = 1.0);
///   `q <= 0` and non-finite values exclude the entry. An entry whose `q`
///   does not parse is skipped rather than poisoning the rest of the header.
/// - `identity` and `*` are not wire encodings here and never select a
///   variant; unknown tokens are ignored the same way.
/// - The winner is the encoding with the highest `q`; a tie prefers
///   [`TransferEncoding::Brotli`] over [`TransferEncoding::Gzip`].
/// - Repeated tokens keep the maximum `q` seen.
/// - The `q` grammar is deliberately LENIENT (whatever `f32` parses):
///   `1e2`, `.5` and `+1` are all accepted; a duplicate `;q=` inside one
///   entry is last-wins; a quoted qvalue (`q="0.9"`, legal RFC 9110
///   syntax) does not parse and skips just that entry; a space between
///   `q` and `=` (`q = 0.8`) does not match the parameter at all, so the
///   entry keeps its default q=1.0 — the safe direction.
/// - Empty input, or input where nothing selectable remains → [`None`].
pub fn negotiate_transfer_encoding(accept_encoding: &str) -> Option<TransferEncoding> {
    let mut brotli_q: Option<f32> = None;
    let mut gzip_q: Option<f32> = None;
    for entry in accept_encoding.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let mut parts = entry.split(';');
        let token = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
        let mut q = 1.0_f32;
        let mut malformed_q = false;
        for param in parts {
            let param = param.trim();
            if let Some(value) = param
                .strip_prefix(['q', 'Q'])
                .and_then(|rest| rest.strip_prefix('='))
            {
                match value.trim().parse::<f32>() {
                    Ok(parsed) => q = parsed,
                    Err(_) => malformed_q = true,
                }
            }
            // Non-q parameters (e.g. "level=9") do not affect selection.
        }
        if malformed_q || !q.is_finite() || q <= 0.0 {
            continue;
        }
        match token.as_str() {
            "br" => brotli_q = Some(brotli_q.map_or(q, |seen| seen.max(q))),
            "gzip" => gzip_q = Some(gzip_q.map_or(q, |seen| seen.max(q))),
            _ => {} // "identity", "*", and unknown tokens never select.
        }
    }
    match (brotli_q, gzip_q) {
        (None, None) => None,
        (Some(_), None) => Some(TransferEncoding::Brotli),
        (None, Some(_)) => Some(TransferEncoding::Gzip),
        (Some(brotli), Some(gzip)) => {
            if brotli >= gzip {
                Some(TransferEncoding::Brotli)
            } else {
                Some(TransferEncoding::Gzip)
            }
        }
    }
}

/// The sibling path for `path` under `enc` (`"m.glb"` → `"m.glb.br"`).
///
/// The suffix is **appended** — the payload's own extension is never
/// replaced — so `"m.tar.glb"` becomes `"m.tar.glb.br"`.
pub fn precompressed_sibling_name(path: &Path, enc: TransferEncoding) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(enc.file_suffix());
    PathBuf::from(name)
}

/// The existing USABLE sibling file next to `path` under `enc`, or
/// [`None`] when there is none — or it is not safe to serve:
///
/// - Regular-file metadata only: a symlink pointing at a regular file is
///   usable, a dangling one is [`None`].
/// - STALENESS: a sibling older than the payload (`mtime` comparison) — or
///   either mtime unreadable, or the payload gone — is treated as stale and
///   answers [`None`]. A stale compressed body is therefore never served;
///   the caller serves the raw payload and may regenerate with
///   [`write_precompressed_siblings`].
///
/// The returned path is exactly [`precompressed_sibling_name`] of `path`.
pub async fn precompressed_sibling(path: &Path, enc: TransferEncoding) -> Option<PathBuf> {
    let sibling = precompressed_sibling_name(path, enc);
    let meta = tokio::fs::metadata(&sibling).await.ok()?;
    if !meta.is_file() {
        return None;
    }
    let sibling_mtime = meta.modified().ok()?;
    let source_mtime = tokio::fs::metadata(path).await.ok()?.modified().ok()?;
    (source_mtime <= sibling_mtime).then_some(sibling)
}

/// Inputs under this many bytes never get siblings (codec headers would eat
/// the saving).
pub const MIN_SIBLING_INPUT_BYTES: u64 = 1024;

/// A sibling is only WRITTEN when compressed ≤ (1 − this ratio) × original —
/// an incompressible payload must not pay disk for nothing.
pub const MIN_SAVING_RATIO: f64 = 0.05;

/// One sibling that was written by [`write_precompressed_siblings`].
#[derive(Clone, Debug)]
pub struct SiblingWritten {
    pub path: PathBuf,
    pub compressed_len: u64,
    pub original_len: u64,
}

/// Outcome of [`write_precompressed_siblings`]. A [`None`] per encoding
/// means no sibling was written (input too small, or below the saving bar)
/// — on the `Ok` path any stale sibling of that encoding was removed, so
/// the disk never contradicts this report. On the `Err` path there is no
/// such promise: see the error semantics on
/// [`write_precompressed_siblings`].
#[derive(Clone, Debug, Default)]
pub struct SiblingReport {
    pub brotli: Option<SiblingWritten>,
    pub gzip: Option<SiblingWritten>,
}

/// Generate `.br` (brotli quality 11, size hint set) and `.gz` (flate2
/// best) siblings next to `path`.
///
/// The file is read **once** into memory (both encoders consume the same
/// buffer) and everything runs on the tokio blocking thread pool. Each
/// sibling is written atomically: compressed bytes land in a uniquely named
/// temporary file in the same directory (`pid + per-call counter + suffix`)
/// and are `rename`d over the final path, so two concurrent generations of
/// one payload cannot collide on a temp name and readers never observe a
/// half-written sibling. Existing siblings are overwritten (content may
/// have changed).
///
/// Decision rules:
///
/// - Input below [`MIN_SIBLING_INPUT_BYTES`] produces no siblings, and
///   stale ones are cleared.
/// - A sibling is written only when
///   `compressed ≤ (1 − MIN_SAVING_RATIO) × original`; below the bar nothing
///   is written and a stale sibling from an earlier generation is removed.
///
/// Read or write failures propagate as [`std::io::Error`]. Clearing a stale
/// sibling is best-effort (a failure is logged, never fails the call).
///
/// # Error semantics
///
/// An [`Err`] leaves the disk AS IT LANDED: siblings already renamed for
/// one encoding stay while the other may be missing or stale, and
/// pre-existing siblings from earlier generations are untouched (the
/// payload may not even have changed). A caller that needs the pair
/// consistent should treat [`Err`] as "no usable sibling for either
/// encoding" — [`precompressed_sibling`]'s staleness rule already refuses
/// a sibling older than the payload — or clear both siblings and retry.
pub async fn write_precompressed_siblings(path: &Path) -> std::io::Result<SiblingReport> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || write_precompressed_siblings_blocking(&path))
        .await
        .map_err(std::io::Error::other)?
}

fn write_precompressed_siblings_blocking(path: &Path) -> std::io::Result<SiblingReport> {
    let original = std::fs::read(path)?;
    let original_len = original.len() as u64;
    if original_len < MIN_SIBLING_INPUT_BYTES {
        clear_stale_sibling(path, TransferEncoding::Brotli);
        clear_stale_sibling(path, TransferEncoding::Gzip);
        return Ok(SiblingReport::default());
    }
    let brotli = compress_brotli(&original)?;
    let gzip = compress_gzip(&original)?;
    Ok(SiblingReport {
        brotli: maybe_write_sibling(path, TransferEncoding::Brotli, &brotli, original_len)?,
        gzip: maybe_write_sibling(path, TransferEncoding::Gzip, &gzip, original_len)?,
    })
}

/// The [`MIN_SAVING_RATIO`] bar: is `compressed_len` small enough relative
/// to `original_len` to justify paying disk for a sibling?
fn is_worth_writing(compressed_len: u64, original_len: u64) -> bool {
    (compressed_len as f64) <= (1.0 - MIN_SAVING_RATIO) * (original_len as f64)
}

fn maybe_write_sibling(
    path: &Path,
    enc: TransferEncoding,
    compressed: &[u8],
    original_len: u64,
) -> std::io::Result<Option<SiblingWritten>> {
    let compressed_len = compressed.len() as u64;
    if !is_worth_writing(compressed_len, original_len) {
        clear_stale_sibling(path, enc);
        return Ok(None);
    }
    let target = precompressed_sibling_name(path, enc);
    write_atomic(&target, compressed)?;
    Ok(Some(SiblingWritten {
        path: target,
        compressed_len,
        original_len,
    }))
}

/// Write `bytes` to `target` atomically: a uniquely named temp file in the
/// same directory (`.<name>.tmp-<pid>-<counter>`), then `rename` over
/// `target`. The pid + per-call counter narrows the name space; uniqueness
/// is ENFORCED with `create_new` (O_EXCL), not assumed — two processes in
/// one pid namespace can produce equal names, and the loser of that race
/// simply allocates the next name instead of truncating a rival's file.
fn write_atomic(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let dir = target.parent().unwrap_or_else(|| Path::new("."));
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy())
        .unwrap_or_default();
    // create_new is O_EXCL: an existing temp name (a rival process in the
    // same pid namespace produces equal pid+counter names) refuses instead
    // of truncating a rival's in-flight file, and the counter simply moves
    // on. Bounded so a pathological race cannot spin forever.
    for _ in 0..64 {
        let tmp = dir.join(format!(
            ".{}.tmp-{}-{}",
            name,
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed),
        ));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        };
        let written = file.write_all(bytes);
        match written {
            Ok(()) => match std::fs::rename(&tmp, target) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(err);
                }
            },
            Err(err) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(err);
            }
        }
    }
    Err(std::io::Error::other(
        "no unique temp name for the precompressed sibling after 64 attempts",
    ))
}

/// Best-effort removal of a stale sibling so the disk never contradicts a
/// report that says "not written".
fn clear_stale_sibling(path: &Path, enc: TransferEncoding) {
    let stale = precompressed_sibling_name(path, enc);
    if let Err(err) = std::fs::remove_file(&stale)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(
            path = %stale.display(),
            error = %err,
            "failed to remove stale precompressed sibling"
        );
    }
}

/// Output-buffer size for both encoders (they stream through a fixed window).
const ENCODER_BUFFER_SIZE: usize = 64 * 1024;

/// Brotli-encode `input` in memory at quality 11 with the size hint set.
fn compress_brotli(input: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() / 2 + 64);
    {
        let params = brotli::enc::BrotliEncoderParams {
            quality: 11,
            size_hint: input.len(),
            ..Default::default()
        };
        let mut writer =
            brotli::CompressorWriter::with_params(&mut out, ENCODER_BUFFER_SIZE, &params);
        writer.write_all(input)?;
        // `finish` emits the final metablock and propagates write errors;
        // relying on `Drop` alone would swallow them.
        writer.finish()?;
    }
    Ok(out)
}

/// Gzip-encode `input` in memory at flate2's best level.
fn compress_gzip(input: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::with_capacity(input.len() / 2 + 64);
    {
        let mut encoder = flate2::write::GzEncoder::new(&mut out, flate2::Compression::best());
        encoder.write_all(input)?;
        // `finish` writes the gzip trailer and propagates write errors.
        encoder.finish()?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Read as _;

    use super::*;

    /// Deterministic pseudo-random bytes (xorshift64) — incompressible, and
    /// no `rand` dependency needed in tests.
    fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
        let mut state = seed | 1;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect()
    }

    /// A payload shaped like a glTF asset: repeated JSON scene text plus a
    /// binary segment of zero padding — highly compressible end to end.
    fn compressible_payload(len: usize) -> Vec<u8> {
        let json_line = br#"{"asset":{"version":"2.0"},"scene":0,"nodes":[{"name":"bench"}]}"#;
        let json_len = len / 2;
        let mut payload = json_line.repeat(json_len / json_line.len() + 1);
        payload.truncate(json_len);
        payload.resize(len, 0);
        payload
    }

    fn temp_file(name: &str, bytes: &[u8]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(name);
        fs::write(&path, bytes).expect("write fixture");
        (dir, path)
    }

    fn decode_brotli(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        brotli::Decompressor::new(bytes, 4096)
            .read_to_end(&mut out)
            .expect("brotli decode");
        out
    }

    fn decode_gzip(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        flate2::read::GzDecoder::new(bytes)
            .read_to_end(&mut out)
            .expect("gzip decode");
        out
    }

    #[test]
    fn encoding_metadata_tokens() {
        assert_eq!(TransferEncoding::Brotli.header_value(), "br");
        assert_eq!(TransferEncoding::Gzip.header_value(), "gzip");
        assert_eq!(TransferEncoding::Brotli.file_suffix(), ".br");
        assert_eq!(TransferEncoding::Gzip.file_suffix(), ".gz");
    }

    #[test]
    fn negotiate_case_insensitive_tokens() {
        assert_eq!(
            negotiate_transfer_encoding("GZIP"),
            Some(TransferEncoding::Gzip)
        );
        assert_eq!(
            negotiate_transfer_encoding("BR"),
            Some(TransferEncoding::Brotli)
        );
        assert_eq!(
            negotiate_transfer_encoding("Br;q=0.9, GZIP;q=1.0"),
            Some(TransferEncoding::Gzip)
        );
        assert_eq!(
            negotiate_transfer_encoding("GZip;q=0.5, bR;q=0.6"),
            Some(TransferEncoding::Brotli)
        );
    }

    #[test]
    fn negotiate_missing_q_beats_explicit_lower() {
        // "br" has no q → 1.0, beating the explicit 0.5 gzip.
        assert_eq!(
            negotiate_transfer_encoding("gzip;q=0.5, br"),
            Some(TransferEncoding::Brotli)
        );
        // Out of order: the highest q wins regardless of position.
        assert_eq!(
            negotiate_transfer_encoding("br;q=0.5, gzip"),
            Some(TransferEncoding::Gzip)
        );
    }

    #[test]
    fn negotiate_zero_q_excludes() {
        assert_eq!(
            negotiate_transfer_encoding("br;q=0, gzip"),
            Some(TransferEncoding::Gzip)
        );
        assert_eq!(negotiate_transfer_encoding("br;q=0.0, gzip;q=0"), None);
    }

    #[test]
    fn negotiate_tie_prefers_brotli() {
        assert_eq!(
            negotiate_transfer_encoding("gzip, br"),
            Some(TransferEncoding::Brotli)
        );
        assert_eq!(
            negotiate_transfer_encoding("gzip;q=1.0, br;q=1.0"),
            Some(TransferEncoding::Brotli)
        );
        assert_eq!(
            negotiate_transfer_encoding("br;q=0.9, gzip;q=0.9"),
            Some(TransferEncoding::Brotli)
        );
    }

    #[test]
    fn negotiate_identity_and_wildcard_never_select() {
        assert_eq!(negotiate_transfer_encoding("identity"), None);
        assert_eq!(negotiate_transfer_encoding("*"), None);
        assert_eq!(negotiate_transfer_encoding("*;q=1, identity;q=1"), None);
        // But they do not block an explicit wire encoding either.
        assert_eq!(
            negotiate_transfer_encoding("*;q=1, gzip;q=0.5"),
            Some(TransferEncoding::Gzip)
        );
    }

    #[test]
    fn negotiate_empty_and_garbage_are_none() {
        assert_eq!(negotiate_transfer_encoding(""), None);
        assert_eq!(negotiate_transfer_encoding("   "), None);
        assert_eq!(negotiate_transfer_encoding(","), None);
        assert_eq!(negotiate_transfer_encoding(";;"), None);
        assert_eq!(negotiate_transfer_encoding("xyzzy;q=1"), None);
    }

    #[test]
    fn negotiate_whitespace_tolerant() {
        assert_eq!(
            negotiate_transfer_encoding("  gzip ,  br ; q=0.9  "),
            Some(TransferEncoding::Gzip)
        );
        assert_eq!(
            negotiate_transfer_encoding(" br ; q=0.9 ,  gzip ; q=0.8 "),
            Some(TransferEncoding::Brotli)
        );
    }

    #[test]
    fn negotiate_duplicate_tokens_take_max_q() {
        // First-seen (0.7) is the max; last-wins (0.3) would lose to 0.6.
        assert_eq!(
            negotiate_transfer_encoding("br;q=0.7, br;q=0.3, gzip;q=0.6"),
            Some(TransferEncoding::Brotli)
        );
        // Max works across a plain (q=1.0) duplicate too.
        assert_eq!(
            negotiate_transfer_encoding("br;q=0.9, br, gzip;q=0.5"),
            Some(TransferEncoding::Brotli)
        );
    }

    #[test]
    fn negotiate_unparseable_q_skips_entry() {
        // A malformed q does not poison the rest of the header; the
        // well-formed entry still negotiates.
        assert_eq!(
            negotiate_transfer_encoding("gzip;q=abc, br"),
            Some(TransferEncoding::Brotli)
        );
        // Nothing well-formed left → None.
        assert_eq!(negotiate_transfer_encoding("gzip;q=abc"), None);
        // Unknown parameters are ignored, q still applies.
        assert_eq!(
            negotiate_transfer_encoding("br;q=0.8;level=9, gzip;q=0.7"),
            Some(TransferEncoding::Brotli)
        );
    }

    #[test]
    fn negotiate_non_finite_and_negative_q_exclude() {
        // The documented exclusion arm (adv S3-2): NaN and infinities
        // exclude the entry just like q <= 0.
        assert_eq!(negotiate_transfer_encoding("br;q=nan"), None);
        assert_eq!(negotiate_transfer_encoding("br;q=inf"), None);
        assert_eq!(negotiate_transfer_encoding("br;q=-0.5"), None);
    }

    #[test]
    fn negotiate_lenient_q_grammar_is_documented_behaviour() {
        // The LENIENT grammar (adv S3-2): whatever f32 parses participates.
        // 1e2 = q 100 — br wins its tie against gzip's q 1 by the br-first
        // rule (same q ranking floor), and .5 parses as a fraction.
        assert_eq!(
            negotiate_transfer_encoding("gzip, br;q=1e2"),
            Some(TransferEncoding::Brotli)
        );
        assert_eq!(
            negotiate_transfer_encoding("br;q=.5, gzip"),
            Some(TransferEncoding::Gzip)
        );
        // A duplicate ;q inside ONE entry is last-wins (adv S3-3,
        // delta S3-Δ1): the second value sticks. The discriminator puts
        // the WINNING value last AND makes gzip's q fall between the two
        // br values, so a first-wins mutation flips the answer to Gzip.
        assert_eq!(
            negotiate_transfer_encoding("br;q=0.1;q=0.9, gzip;q=0.5"),
            Some(TransferEncoding::Brotli)
        );
        // A quoted qvalue (legal RFC 9110) does not parse and skips the
        // entry — the documented malformed arm, not a panic.
        assert_eq!(negotiate_transfer_encoding("br;q=\"0.9\""), None);
    }

    #[test]
    fn sibling_name_appends_suffix() {
        let path = Path::new("m.glb");
        assert_eq!(
            precompressed_sibling_name(path, TransferEncoding::Brotli),
            PathBuf::from("m.glb.br")
        );
        assert_eq!(
            precompressed_sibling_name(path, TransferEncoding::Gzip),
            PathBuf::from("m.glb.gz")
        );
    }

    #[test]
    fn sibling_name_keeps_extensions_and_nesting() {
        assert_eq!(
            precompressed_sibling_name(Path::new("m.tar.glb"), TransferEncoding::Brotli),
            PathBuf::from("m.tar.glb.br")
        );
        assert_eq!(
            precompressed_sibling_name(Path::new("model"), TransferEncoding::Gzip),
            PathBuf::from("model.gz")
        );
        assert_eq!(
            precompressed_sibling_name(Path::new("/a/b/c/m.glb"), TransferEncoding::Gzip),
            PathBuf::from("/a/b/c/m.glb.gz")
        );
    }

    #[tokio::test]
    async fn precompressed_sibling_detects_existing_file_only() {
        let (_dir, path) = temp_file("m.glb", b"payload");
        assert!(
            precompressed_sibling(&path, TransferEncoding::Brotli)
                .await
                .is_none()
        );
        fs::write(
            precompressed_sibling_name(&path, TransferEncoding::Brotli),
            b"br",
        )
        .expect("write sibling");
        assert_eq!(
            precompressed_sibling(&path, TransferEncoding::Brotli).await,
            Some(precompressed_sibling_name(&path, TransferEncoding::Brotli))
        );
        // A directory at the sibling path is not a sibling file.
        fs::create_dir(precompressed_sibling_name(&path, TransferEncoding::Gzip)).expect("mkdir");
        assert!(
            precompressed_sibling(&path, TransferEncoding::Gzip)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn precompressed_sibling_refuses_a_stale_sibling() {
        // Staleness rule (seam S3-1): a sibling OLDER than the payload is
        // refused — a stale compressed body must never be served.
        let (_dir, path) = temp_file("m.glb", &compressible_payload(48 * 1024));
        write_precompressed_siblings(&path).await.expect("generate");
        assert!(
            precompressed_sibling(&path, TransferEncoding::Gzip)
                .await
                .is_some(),
            "a fresh generation is usable"
        );
        // Rewrite the payload (same bytes — only the mtime moves, so this
        // is pure staleness, not a content-driven clear): the sibling is
        // now older than the source and must answer None. The sleep keeps
        // the two mtimes apart beyond filesystem timestamp granularity.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        fs::write(&path, compressible_payload(48 * 1024)).expect("touch payload");
        assert_eq!(
            precompressed_sibling(&path, TransferEncoding::Gzip).await,
            None,
            "a sibling older than the payload is refused"
        );
        // Regenerating makes the sibling fresh again.
        write_precompressed_siblings(&path)
            .await
            .expect("regenerate");
        assert!(
            precompressed_sibling(&path, TransferEncoding::Gzip)
                .await
                .is_some(),
        );
    }

    #[tokio::test]
    async fn precompressed_sibling_follows_symlink_to_file() {
        let (dir, path) = temp_file("m.glb", b"payload");
        // The existence check follows symlinks: a symlink pointing at a
        // regular file is a valid sibling (metadata.is_file() sees through it).
        let real = dir.path().join("real.br");
        fs::write(&real, b"br-bytes").expect("write real sibling");
        std::os::unix::fs::symlink(
            &real,
            precompressed_sibling_name(&path, TransferEncoding::Brotli),
        )
        .expect("create symlink sibling");
        assert_eq!(
            precompressed_sibling(&path, TransferEncoding::Brotli).await,
            Some(precompressed_sibling_name(&path, TransferEncoding::Brotli))
        );
    }

    #[test]
    fn saving_bar_boundary() {
        // 0.95 × 19 = 18.05: 18 passes, 19 fails.
        assert!(is_worth_writing(18, 19));
        assert!(!is_worth_writing(19, 19));
        // Zero saving never passes; a comfortable 20% saving does.
        assert!(!is_worth_writing(100, 100));
        assert!(is_worth_writing(80, 100));
    }

    #[tokio::test]
    async fn write_writes_both_siblings_and_round_trips() {
        let original = compressible_payload(64 * 1024);
        let (_dir, path) = temp_file("m.glb", &original);
        let report = write_precompressed_siblings(&path).await.expect("write ok");

        let brotli_written = report.brotli.expect("brotli sibling written");
        let gzip_written = report.gzip.expect("gzip sibling written");
        assert_eq!(brotli_written.original_len, original.len() as u64);
        assert_eq!(gzip_written.original_len, original.len() as u64);
        assert_eq!(
            brotli_written.path,
            precompressed_sibling_name(&path, TransferEncoding::Brotli)
        );
        assert!(
            brotli_written.compressed_len as f64
                <= (1.0 - MIN_SAVING_RATIO) * brotli_written.original_len as f64
        );

        assert_eq!(
            decode_brotli(&fs::read(&brotli_written.path).expect("read")),
            original
        );
        assert_eq!(
            decode_gzip(&fs::read(&gzip_written.path).expect("read")),
            original
        );
    }

    #[tokio::test]
    async fn write_skips_incompressible_and_clears_stale() {
        let original = pseudo_random(16 * 1024, 0x5EED);
        let (_dir, path) = temp_file("noise.bin", &original);
        // Pre-seeded stale siblings must be cleaned away: the disk must not
        // contradict the None report.
        fs::write(
            precompressed_sibling_name(&path, TransferEncoding::Brotli),
            b"stale",
        )
        .expect("seed stale br");
        fs::write(
            precompressed_sibling_name(&path, TransferEncoding::Gzip),
            b"stale",
        )
        .expect("seed stale gz");

        let report = write_precompressed_siblings(&path).await.expect("write ok");
        assert!(report.brotli.is_none());
        assert!(report.gzip.is_none());
        assert!(!precompressed_sibling_name(&path, TransferEncoding::Brotli).exists());
        assert!(!precompressed_sibling_name(&path, TransferEncoding::Gzip).exists());
    }

    #[tokio::test]
    async fn write_skips_input_below_min_bytes() {
        let original = compressible_payload(512);
        assert!((original.len() as u64) < MIN_SIBLING_INPUT_BYTES);
        let (_dir, path) = temp_file("tiny.glb", &original);
        fs::write(
            precompressed_sibling_name(&path, TransferEncoding::Gzip),
            b"stale",
        )
        .expect("seed stale gz");

        let report = write_precompressed_siblings(&path).await.expect("write ok");
        assert!(report.brotli.is_none());
        assert!(report.gzip.is_none());
        assert!(!precompressed_sibling_name(&path, TransferEncoding::Brotli).exists());
        assert!(!precompressed_sibling_name(&path, TransferEncoding::Gzip).exists());
    }

    #[tokio::test]
    async fn write_overwrites_previous_generation() {
        let first = compressible_payload(32 * 1024);
        let (_dir, path) = temp_file("m.glb", &first);
        let first_report = write_precompressed_siblings(&path).await.expect("write ok");

        let second = compressible_payload(48 * 1024);
        fs::write(&path, &second).expect("rewrite fixture");
        let second_report = write_precompressed_siblings(&path).await.expect("write ok");

        let brotli_written = second_report.brotli.expect("brotli sibling written");
        assert_eq!(brotli_written.original_len, second.len() as u64);
        // The sibling on disk is the SECOND generation (decodes to the new
        // content), not a stale copy of the first one.
        assert_eq!(
            decode_brotli(&fs::read(&brotli_written.path).expect("read")),
            second
        );
        assert!(first_report.brotli.is_some() && first_report.gzip.is_some());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn concurrent_writes_do_not_collide() {
        let original = compressible_payload(64 * 1024);
        let (_dir, path) = temp_file("m.glb", &original);

        let handles: Vec<_> = (0..8)
            .map(|_| {
                let target = path.clone();
                tokio::spawn(async move { write_precompressed_siblings(&target).await })
            })
            .collect();
        for handle in handles {
            let report = handle.await.expect("join").expect("write ok");
            assert!(report.brotli.is_some() && report.gzip.is_some());
        }

        // Final state: both siblings complete (never torn) and decode to
        // the original bytes.
        let brotli_sibling = precompressed_sibling(&path, TransferEncoding::Brotli)
            .await
            .expect("brotli sibling exists");
        let gzip_sibling = precompressed_sibling(&path, TransferEncoding::Gzip)
            .await
            .expect("gzip sibling exists");
        assert_eq!(
            decode_brotli(&fs::read(&brotli_sibling).expect("read")),
            original
        );
        assert_eq!(
            decode_gzip(&fs::read(&gzip_sibling).expect("read")),
            original
        );
        // No temp leftovers from any generation.
        for entry in fs::read_dir(path.parent().expect("dir")).expect("read_dir") {
            let name = entry.expect("entry").file_name();
            assert!(
                !name.to_string_lossy().contains(".tmp-"),
                "leftover tmp: {name:?}"
            );
        }
    }
}
