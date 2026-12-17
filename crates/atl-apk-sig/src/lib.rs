// SPDX-License-Identifier: AGPL-3.0-or-later
//! The signing certificate of an APK: the first certificate of the first signer of its APK Signature Scheme v2 block (v3 when there is no v2).
//! v1 (JAR) signatures are not read: an APK that has only those has no block and is refused.
//! Layout: the end-of-central-directory record gives the central directory's offset; the signing block ends there with a footer of its size (8 bytes) and the magic `APK Sig Block 42`.
//! The block holds ID-value pairs (v2 = 0x7109871a, v3 = 0xf05368c0). A v2/v3 value is a length-prefixed sequence of signers; a signer starts with its signed data, which holds the digests, then the certificates (DER).
//! Every length is checked: a truncated or hostile file is an error, never a panic.
//! [`manifest_package`] and [`manifest_split`] read the package name and the split name from a binary XML AndroidManifest.xml (the root `<manifest package>` and `<manifest split>`); the zip entry they come from is the caller's to read.

use anyhow::{Context, Result, bail, ensure};

/// The end-of-central-directory record without its comment.
const EOCD_LEN: usize = 22;
/// The comment length is a 16-bit field.
const MAX_COMMENT: usize = u16::MAX as usize;
const MAGIC: &[u8; 16] = b"APK Sig Block 42";
/// The footer after the pairs: the block size (8 bytes) and the magic.
const FOOTER: usize = 8 + MAGIC.len();
const ID_V2: u32 = 0x7109_871a;
const ID_V3: u32 = 0xf053_68c0;

/// The DER bytes of the signing certificate: the one `apksigner --print-certs` digests as `Signer #1`.
pub fn signing_certificate(apk: &[u8]) -> Result<&[u8]> {
    let pairs = signing_pairs(apk)?;
    let value = match pair_value(pairs, ID_V2)? {
        Some(value) => value,
        None => pair_value(pairs, ID_V3)?
            .context("no APK Signature Scheme v2 or v3 block (a v1-only APK is not read)")?,
    };
    let (signers, _) = field(value)?;
    let (signer, _) = field(signers)?;
    let (signed, _) = field(signer)?;
    let (_digests, rest) = field(signed)?;
    let (certificates, _) = field(rest)?;
    let (cert, _) = field(certificates)?;
    ensure!(!cert.is_empty(), "the first signer's certificate is empty");
    Ok(cert)
}

/// The ID-value pairs of the signing block: the bytes between its leading size and its footer.
fn signing_pairs(apk: &[u8]) -> Result<&[u8]> {
    let eocd = end_of_central_directory(apk)?;
    let cd = u32::from_le_bytes(apk[eocd + 16..eocd + 20].try_into()?) as usize;
    ensure!(cd != 0xffff_ffff, "zip64 central directory: not read");
    ensure!(
        cd >= FOOTER && cd <= eocd,
        "central directory offset {cd} lies outside the zip records"
    );
    let footer = &apk[cd - FOOTER..cd];
    ensure!(
        &footer[8..] == MAGIC,
        "no APK signing block before the central directory (not signed, or v1 only)"
    );
    let size = u64::from_le_bytes(footer[..8].try_into()?);
    let Some(total) = size.checked_add(8).filter(|t| *t <= cd as u64) else {
        bail!("signing block size {size} does not fit before the central directory");
    };
    ensure!(
        size >= FOOTER as u64,
        "signing block size {size} is below its footer"
    );
    let start = cd - total as usize;
    let leading = u64::from_le_bytes(apk[start..start + 8].try_into()?);
    ensure!(
        leading == size,
        "signing block sizes differ: {leading} leading, {size} trailing"
    );
    Ok(&apk[start + 8..cd - FOOTER])
}

/// Offset of the end-of-central-directory record: the signature whose comment length runs to the end of the file.
fn end_of_central_directory(apk: &[u8]) -> Result<usize> {
    ensure!(
        apk.len() >= EOCD_LEN,
        "{} bytes: shorter than an end-of-central-directory record",
        apk.len()
    );
    let last = apk.len() - EOCD_LEN;
    let first = last.saturating_sub(MAX_COMMENT);
    for at in (first..=last).rev() {
        if apk[at..at + 4] == *b"PK\x05\x06" {
            let comment = usize::from(u16::from_le_bytes([apk[at + 20], apk[at + 21]]));
            if at + EOCD_LEN + comment == apk.len() {
                return Ok(at);
            }
        }
    }
    bail!("no end-of-central-directory record: not a zip file")
}

/// The value of the first pair with `id`. A pair is a u64 length covering the id and the value, then the u32 id, then the value.
fn pair_value(mut pairs: &[u8], id: u32) -> Result<Option<&[u8]>> {
    while !pairs.is_empty() {
        ensure!(
            pairs.len() >= 12,
            "truncated ID-value pair in the signing block"
        );
        let len = u64::from_le_bytes(pairs[..8].try_into()?);
        ensure!(
            len >= 4 && len <= (pairs.len() - 8) as u64,
            "ID-value pair of {len} bytes overruns the signing block"
        );
        let len = len as usize;
        if u32::from_le_bytes(pairs[8..12].try_into()?) == id {
            return Ok(Some(&pairs[12..8 + len]));
        }
        pairs = &pairs[8 + len..];
    }
    Ok(None)
}

/// The first u32-LE-length-prefixed field of `buf`, and the bytes after it.
fn field(buf: &[u8]) -> Result<(&[u8], &[u8])> {
    let head = buf.get(..4).context("truncated length field")?;
    let len = u32::from_le_bytes(head.try_into()?) as usize;
    let body = &buf[4..];
    ensure!(
        len <= body.len(),
        "length field of {len} bytes overruns its {} bytes",
        body.len()
    );
    Ok(body.split_at(len))
}

const RES_STRING_POOL: u16 = 0x0001;
const RES_XML: u16 = 0x0003;
const RES_XML_START_ELEMENT: u16 = 0x0102;
/// String-pool flag: UTF-8 strings (else UTF-16).
const UTF8_FLAG: u32 = 1 << 8;
/// `Res_value.dataType` of a string value.
const TYPE_STRING: u8 = 0x03;
const NO_ENTRY: u32 = 0xffff_ffff;

/// The `package` attribute of the root element of a binary XML manifest (`ResXMLTree`, frameworks/base/libs/androidfw/include/androidfw/ResourceTypes.h).
/// Only the first start element is read: it must be `<manifest>`.
pub fn manifest_package(manifest: &[u8]) -> Result<String> {
    root_attribute(manifest, "package")?.context("<manifest> has no package attribute")
}

/// The `split` attribute of the root `<manifest>`: the split name of a split APK, None for a base APK (`ApkLite.getSplitName`).
pub fn manifest_split(manifest: &[u8]) -> Result<Option<String>> {
    root_attribute(manifest, "split")
}

/// The string attribute `name` of the root element of a binary XML manifest; None when the element has none.
fn root_attribute(manifest: &[u8], name: &str) -> Result<Option<String>> {
    ensure!(u16_at(manifest, 0)? == RES_XML, "not a binary XML manifest");
    let mut strings = None;
    let mut at = usize::from(u16_at(manifest, 2)?);
    while at < manifest.len() {
        let kind = u16_at(manifest, at)?;
        let header = usize::from(u16_at(manifest, at + 2)?);
        let size = u32_at(manifest, at + 4)? as usize;
        ensure!(
            header >= 8
                && size >= header
                && at.checked_add(size).is_some_and(|e| e <= manifest.len()),
            "malformed binary XML chunk at {at}"
        );
        let chunk = &manifest[at..at + size];
        match kind {
            RES_STRING_POOL => strings = Some(string_pool(chunk)?),
            RES_XML_START_ELEMENT => {
                let pool = strings
                    .as_deref()
                    .context("binary XML: an element before its string pool")?;
                return root_string(chunk, pool, name);
            }
            _ => {}
        }
        at += size;
    }
    bail!("binary XML manifest has no element")
}

/// The attribute `name` of the first start element: `<manifest>`'s 20-byte attributes follow its 16-byte node header and 20-byte `attrExt`.
fn root_string(chunk: &[u8], strings: &[String], name: &str) -> Result<Option<String>> {
    ensure!(
        string(strings, u32_at(chunk, 20)?)? == "manifest",
        "the root element is not <manifest>"
    );
    let first = 16 + usize::from(u16_at(chunk, 24)?);
    let stride = usize::from(u16_at(chunk, 26)?);
    ensure!(stride >= 20, "attribute size {stride} below 20");
    for i in 0..usize::from(u16_at(chunk, 28)?) {
        let a = first + i * stride;
        if string(strings, u32_at(chunk, a + 4)?)? != name {
            continue;
        }
        let raw = u32_at(chunk, a + 8)?;
        if raw != NO_ENTRY {
            return Ok(Some(string(strings, raw)?.to_owned()));
        }
        // typedValue: size u16, res0 u8, dataType u8, data u32
        ensure!(
            chunk.get(a + 15) == Some(&TYPE_STRING),
            "<manifest {name}> is not a string"
        );
        return Ok(Some(string(strings, u32_at(chunk, a + 16)?)?.to_owned()));
    }
    Ok(None)
}

/// The strings of a string-pool chunk.
fn string_pool(chunk: &[u8]) -> Result<Vec<String>> {
    let header = usize::from(u16_at(chunk, 2)?);
    let count = u32_at(chunk, 8)? as usize;
    ensure!(
        count <= chunk.len() / 4,
        "string count {count} overruns the pool"
    );
    let utf8 = u32_at(chunk, 16)? & UTF8_FLAG != 0;
    let data = u32_at(chunk, 20)? as usize;
    (0..count)
        .map(|i| {
            let offset = u32_at(chunk, header + 4 * i)? as usize;
            decode_string(chunk, data + offset, utf8)
        })
        .collect()
}

/// One string at `at`: a length (UTF-8: characters then bytes; UTF-16: units; a high bit adds a second length word), then the text.
fn decode_string(chunk: &[u8], at: usize, utf8: bool) -> Result<String> {
    if utf8 {
        let (_, chars) = short_len8(chunk, at)?;
        let (len, n) = short_len8(chunk, at + chars)?;
        let text = bytes_at(chunk, at + chars + n, len)?;
        String::from_utf8(text.to_vec()).context("string is not UTF-8")
    } else {
        let (units, n) = if u16_at(chunk, at)? & 0x8000 != 0 {
            let high = u32::from(u16_at(chunk, at)? & 0x7fff);
            (
                ((high << 16) | u32::from(u16_at(chunk, at + 2)?)) as usize,
                4,
            )
        } else {
            (usize::from(u16_at(chunk, at)?), 2)
        };
        let text = bytes_at(chunk, at + n, units * 2)?;
        let wide: Vec<u16> = (0..units)
            .map(|i| u16::from_le_bytes([text[2 * i], text[2 * i + 1]]))
            .collect();
        String::from_utf16(&wide).context("string is not UTF-16")
    }
}

/// A UTF-8 pool length: one byte, or two when the high bit is set. Returns (length, bytes used).
fn short_len8(chunk: &[u8], at: usize) -> Result<(usize, usize)> {
    let first = bytes_at(chunk, at, 1)?[0];
    if first & 0x80 == 0 {
        return Ok((usize::from(first), 1));
    }
    let second = bytes_at(chunk, at + 1, 1)?[0];
    Ok(((usize::from(first & 0x7f) << 8) | usize::from(second), 2))
}

fn string(strings: &[String], index: u32) -> Result<&str> {
    strings
        .get(index as usize)
        .map(String::as_str)
        .with_context(|| format!("string index {index} outside the pool"))
}

fn bytes_at(buf: &[u8], at: usize, len: usize) -> Result<&[u8]> {
    at.checked_add(len)
        .and_then(|end| buf.get(at..end))
        .with_context(|| format!("truncated binary XML: {len} bytes at {at}"))
}

fn u16_at(buf: &[u8], at: usize) -> Result<u16> {
    let b = bytes_at(buf, at, 2)?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

fn u32_at(buf: &[u8], at: usize) -> Result<u32> {
    let b = bytes_at(buf, at, 4)?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

/// A binary XML manifest with one `<manifest package=...>` element: UTF-16 strings, as aapt2 writes them (test fixtures use it).
pub fn manifest_xml(package: &str) -> Vec<u8> {
    encode_manifest(&[("package", package)], false)
}

/// [`manifest_xml`] of a split APK: `<manifest package=... split=...>`.
pub fn split_manifest_xml(package: &str, split: &str) -> Vec<u8> {
    encode_manifest(&[("package", package), ("split", split)], false)
}

/// The encoder behind [`manifest_xml`]: a document with a string pool (`utf8` picks the encoding) and one `<manifest>` start element holding the string attributes `attributes`.
fn encode_manifest(attributes: &[(&str, &str)], utf8: bool) -> Vec<u8> {
    fn encode(s: &str, utf8: bool) -> Vec<u8> {
        if utf8 {
            let mut out = vec![s.chars().count() as u8, s.len() as u8];
            out.extend_from_slice(s.as_bytes());
            out.push(0);
            out
        } else {
            let mut out = (s.encode_utf16().count() as u16).to_le_bytes().to_vec();
            for unit in s.encode_utf16() {
                out.extend_from_slice(&unit.to_le_bytes());
            }
            out.extend_from_slice(&[0, 0]);
            out
        }
    }
    // string i: 0 = "manifest", then each attribute's name and value
    let names: Vec<&str> = std::iter::once("manifest")
        .chain(attributes.iter().flat_map(|(n, v)| [*n, *v]))
        .collect();
    let mut data = Vec::new();
    let mut offsets = Vec::new();
    for s in &names {
        offsets.extend_from_slice(&(data.len() as u32).to_le_bytes());
        data.extend_from_slice(&encode(s, utf8));
    }
    while data.len() % 4 != 0 {
        data.push(0);
    }
    let pool_size = 28 + offsets.len() + data.len();
    let mut pool = Vec::new();
    pool.extend_from_slice(&RES_STRING_POOL.to_le_bytes());
    pool.extend_from_slice(&28u16.to_le_bytes());
    pool.extend_from_slice(&(pool_size as u32).to_le_bytes());
    pool.extend_from_slice(&(names.len() as u32).to_le_bytes());
    pool.extend_from_slice(&0u32.to_le_bytes());
    pool.extend_from_slice(&(if utf8 { UTF8_FLAG } else { 0 }).to_le_bytes());
    pool.extend_from_slice(&((28 + offsets.len()) as u32).to_le_bytes());
    pool.extend_from_slice(&0u32.to_le_bytes());
    pool.extend_from_slice(&offsets);
    pool.extend_from_slice(&data);
    // start element: node header (16), attrExt (20), the attributes (20 each)
    let count = attributes.len();
    let mut element = Vec::new();
    element.extend_from_slice(&RES_XML_START_ELEMENT.to_le_bytes());
    element.extend_from_slice(&16u16.to_le_bytes());
    element.extend_from_slice(&((36 + 20 * count) as u32).to_le_bytes());
    element.extend_from_slice(&[1, 0, 0, 0, 0xff, 0xff, 0xff, 0xff]);
    element.extend_from_slice(&[0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0]);
    element.extend_from_slice(&[20, 0, 20, 0]);
    element.extend_from_slice(&(count as u16).to_le_bytes());
    element.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    for i in 0..count {
        let (name, value) = ((1 + 2 * i) as u32, (2 + 2 * i) as u32);
        element.extend_from_slice(&[0xff, 0xff, 0xff, 0xff]);
        element.extend_from_slice(&name.to_le_bytes());
        element.extend_from_slice(&value.to_le_bytes());
        element.extend_from_slice(&[8, 0, 0, TYPE_STRING]);
        element.extend_from_slice(&value.to_le_bytes());
    }
    let mut out = RES_XML.to_le_bytes().to_vec();
    out.extend_from_slice(&8u16.to_le_bytes());
    out.extend_from_slice(&((8 + pool.len() + element.len()) as u32).to_le_bytes());
    out.extend_from_slice(&pool);
    out.extend_from_slice(&element);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const CERT: &[u8] = b"ATL test certificate";

    /// A u32-LE-length-prefixed field.
    fn field_bytes(body: &[u8]) -> Vec<u8> {
        let mut out = (body.len() as u32).to_le_bytes().to_vec();
        out.extend_from_slice(body);
        out
    }

    /// One ID-value pair.
    fn pair(id: u32, value: &[u8]) -> Vec<u8> {
        let mut out = ((value.len() + 4) as u64).to_le_bytes().to_vec();
        out.extend_from_slice(&id.to_le_bytes());
        out.extend_from_slice(value);
        out
    }

    /// A v2 value, or a v3 one (min/max SDK words after the signed data, which the reader skips).
    fn signers_value(cert: &[u8], v3: bool) -> Vec<u8> {
        let digests = field_bytes(&field_bytes(b"digest record"));
        let certificates = field_bytes(&field_bytes(cert));
        let signed = [digests, certificates, field_bytes(b"")].concat();
        let mut signer = field_bytes(&signed);
        if v3 {
            signer.extend_from_slice(&[0; 8]);
        }
        signer.extend_from_slice(&field_bytes(b"signature"));
        signer.extend_from_slice(&field_bytes(b"public key"));
        field_bytes(&field_bytes(&signer))
    }

    /// The zip records after the local entries: a central directory entry and the end record.
    fn zip_tail(mut file: Vec<u8>) -> Vec<u8> {
        let cd = file.len();
        file.extend_from_slice(b"PK\x01\x02 central directory entry");
        let cd_size = (file.len() - cd) as u32;
        file.extend_from_slice(b"PK\x05\x06");
        file.extend_from_slice(&[0; 4]);
        file.extend_from_slice(&[1, 0, 1, 0]);
        file.extend_from_slice(&cd_size.to_le_bytes());
        file.extend_from_slice(&(cd as u32).to_le_bytes());
        file.extend_from_slice(&0u16.to_le_bytes());
        file
    }

    /// A signed-looking file: a local entry, the signing block holding `pairs`, the zip records.
    fn apk_with_block(pairs: &[u8]) -> Vec<u8> {
        let mut file = b"PK\x03\x04 local entry".to_vec();
        let size = (pairs.len() + FOOTER) as u64;
        file.extend_from_slice(&size.to_le_bytes());
        file.extend_from_slice(pairs);
        file.extend_from_slice(&size.to_le_bytes());
        file.extend_from_slice(MAGIC);
        zip_tail(file)
    }

    fn message(err: anyhow::Error) -> String {
        format!("{err:#}")
    }

    #[test]
    fn reads_the_v2_certificate() {
        let apk = apk_with_block(&pair(ID_V2, &signers_value(CERT, false)));
        assert_eq!(signing_certificate(&apk).unwrap(), CERT);
    }

    #[test]
    fn falls_back_to_v3_and_prefers_v2() {
        let v3 = apk_with_block(&pair(ID_V3, &signers_value(b"v3 cert", true)));
        assert_eq!(signing_certificate(&v3).unwrap(), b"v3 cert");
        let both = apk_with_block(
            &[
                pair(ID_V3, &signers_value(b"v3 cert", true)),
                pair(ID_V2, &signers_value(CERT, false)),
            ]
            .concat(),
        );
        assert_eq!(signing_certificate(&both).unwrap(), CERT);
    }

    #[test]
    fn refuses_unsigned_and_v1_only_files() {
        // the central directory directly after 64 bytes of local data: no footer before it
        let unsigned = zip_tail(vec![b'x'; 64]);
        let err = message(signing_certificate(&unsigned).unwrap_err());
        assert!(err.contains("no APK signing block"), "{err}");
        let v1 = apk_with_block(&pair(0x1234_5678, b"not a signature scheme"));
        let err = message(signing_certificate(&v1).unwrap_err());
        assert!(err.contains("no APK Signature Scheme v2 or v3"), "{err}");
        let err = message(signing_certificate(b"abc").unwrap_err());
        assert!(err.contains("shorter"), "{err}");
    }

    #[test]
    fn corrupt_lengths_are_errors() {
        let mut pairs = 1000u64.to_le_bytes().to_vec();
        pairs.extend_from_slice(&ID_V2.to_le_bytes());
        let overrun = apk_with_block(&pairs);
        assert!(message(signing_certificate(&overrun).unwrap_err()).contains("overruns"));
        let short_field = apk_with_block(&pair(ID_V2, &1000u32.to_le_bytes()));
        assert!(message(signing_certificate(&short_field).unwrap_err()).contains("overruns"));
    }

    #[test]
    fn manifest_package_reads_both_string_encodings() {
        const GMS: &str = "com.google.android.gms";
        assert_eq!(
            manifest_package(&encode_manifest(&[("package", GMS)], false)).unwrap(),
            GMS
        );
        assert_eq!(
            manifest_package(&encode_manifest(&[("package", GMS)], true)).unwrap(),
            GMS
        );
        assert_eq!(
            manifest_package(&manifest_xml("com.android.vending")).unwrap(),
            "com.android.vending"
        );
    }

    /// A split APK names its split, a base APK has none; the package is read beside it.
    #[test]
    fn manifest_split_reads_the_split_attribute() {
        let split = split_manifest_xml("com.example.app", "config.arm64_v8a");
        assert_eq!(
            manifest_split(&split).unwrap().as_deref(),
            Some("config.arm64_v8a")
        );
        assert_eq!(manifest_package(&split).unwrap(), "com.example.app");
        assert_eq!(
            manifest_split(&manifest_xml("com.example.app")).unwrap(),
            None
        );
    }

    #[test]
    fn manifest_package_refuses_truncated_or_foreign_input() {
        let err = message(manifest_package(b"<manifest package=\"x\"/>").unwrap_err());
        assert!(err.contains("not a binary XML"), "{err}");
        // every proper prefix is an error: a chunk size that overruns the input
        let full = manifest_xml("com.android.vending");
        for n in 0..full.len() {
            assert!(manifest_package(&full[..n]).is_err(), "{n} bytes read");
        }
    }
}
