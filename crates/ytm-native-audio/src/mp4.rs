//! The one thing Symphonia does not tell us about an MP4: the edit list, which
//! says how many priming samples the AAC encoder put in front of the audio.

use std::io::{Read, Seek, SeekFrom};

/// Trim information from a track's edit list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct EditList {
    /// Samples (in `timescale` units) before the audio starts.
    pub media_time: u64,
    /// Media timescale (units per second).
    pub timescale: u32,
    /// Length of the audio in media-timescale units, when the file states one.
    /// Keeping it in the media timescale avoids a round trip through whole
    /// milliseconds, which would trim up to a millisecond of real audio.
    pub duration_media: Option<u64>,
}

fn boxes(data: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    let mut rest = data;
    std::iter::from_fn(move || {
        let size = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        let kind = rest.get(4..8)?;
        if size < 8 {
            return None;
        }
        let body = rest.get(8..size.min(rest.len()))?;
        rest = rest.get(size.min(rest.len())..)?;
        Some((kind, body))
    })
}

fn child<'a>(data: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(data).find(|(found, _)| *found == kind).map(|(_, body)| body)
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(data.get(at..at + 8)?.try_into().ok()?))
}

/// `mvhd`/`mdhd` timescale.
fn timescale(header: &[u8]) -> Option<u32> {
    let at = if *header.first()? == 1 { 20 } else { 12 };
    u32_at(header, at).filter(|&scale| scale > 0)
}

/// Reads the edit list of the first audio track from the start of a file.
pub(crate) fn edit_list(head: &[u8]) -> Option<EditList> {
    let moov = child(head, b"moov")?;
    let movie_scale = child(moov, b"mvhd").and_then(timescale);
    let trak =
        boxes(moov).filter(|(kind, _)| *kind == b"trak").map(|(_, body)| body).find(|trak| {
            child(trak, b"mdia")
                .and_then(|mdia| child(mdia, b"hdlr"))
                .is_some_and(|hdlr| hdlr.get(8..12) == Some(b"soun"))
        })?;
    let media_scale = child(child(trak, b"mdia")?, b"mdhd").and_then(timescale)?;
    let elst = child(child(trak, b"edts")?, b"elst")?;
    let wide = *elst.first()? == 1;
    let entries = u32_at(elst, 4)?.min(64) as usize;
    let size = if wide { 20 } else { 12 };
    (0..entries).find_map(|index| {
        let at = 8 + index * size;
        let (duration, media_time) = if wide {
            (u64_at(elst, at)?, u64_at(elst, at + 8)? as i64)
        } else {
            (u64::from(u32_at(elst, at)?), i64::from(u32_at(elst, at + 4)? as i32))
        };
        // A negative time is an empty edit (a delay), not priming.
        let media_time = u64::try_from(media_time).ok()?;
        let duration_media = movie_scale.filter(|_| duration > 0).map(|scale| {
            let units = u128::from(duration) * u128::from(media_scale) / u128::from(scale);
            u64::try_from(units).unwrap_or(u64::MAX)
        });
        Some(EditList { media_time, timescale: media_scale, duration_media })
    })
}

/// `(priming, length)` in samples from an `iTunSMPB` tag, the older way an AAC
/// encoder states its delay and padding.
pub(crate) fn itunes_gapless(head: &[u8]) -> Option<(u64, u64)> {
    let moov = child(head, b"moov")?;
    let meta = child(child(moov, b"udta")?, b"meta")?;
    // `meta` is a full box: four bytes of version and flags come first.
    let ilst = child(meta.get(4..)?, b"ilst")?;
    boxes(ilst).filter(|(kind, _)| *kind == b"----").find_map(|(_, tag)| {
        if child(tag, b"name")?.get(4..)? != b"iTunSMPB" {
            return None;
        }
        let text = std::str::from_utf8(child(tag, b"data")?.get(8..)?).ok()?;
        let mut fields = text.split_whitespace().map(|field| u64::from_str_radix(field, 16).ok());
        let (_, priming, _, length) =
            (fields.next()??, fields.next()??, fields.next()??, fields.next()??);
        (length > 0).then_some((priming, length))
    })
}

/// Where the fragments of a fragmented MP4 lie, from its `sidx`.
#[derive(Debug, PartialEq)]
pub(crate) struct SegmentIndex {
    /// `ftyp` and `moov`, what a reader needs before any fragment.
    pub init: Vec<u8>,
    /// `(start in seconds, byte offset)` of each fragment, in order.
    pub parts: Vec<(f64, u64)>,
}

/// Largest header box read while looking for the index.
const HEADER_LIMIT: u64 = 4 * 1024 * 1024;

/// Reads the headers from the start of `file` up to its `sidx`. `None` for
/// anything but a fragmented file with a flat index before its first fragment.
pub(crate) fn segment_index(file: &mut (impl Read + Seek)) -> Option<SegmentIndex> {
    let mut init = Vec::new();
    let mut fragmented = false;
    let mut at = 0u64;
    file.seek(SeekFrom::Start(0)).ok()?;
    loop {
        let mut head = [0u8; 8];
        file.read_exact(&mut head).ok()?;
        let size = u64::from(u32::from_be_bytes(head[..4].try_into().ok()?));
        let kind: [u8; 4] = head[4..].try_into().ok()?;
        if !(8..=HEADER_LIMIT).contains(&size) || matches!(&kind, b"mdat" | b"moof") {
            return None;
        }
        let mut body = vec![0u8; size as usize - 8];
        file.read_exact(&mut body).ok()?;
        at += size;
        match &kind {
            b"sidx" => {
                let parts = sidx_parts(&body, at)?;
                return (fragmented && !parts.is_empty()).then_some(SegmentIndex { init, parts });
            }
            b"ftyp" | b"moov" => {
                fragmented |= &kind == b"moov" && child(&body, b"mvex").is_some();
                init.extend(head);
                init.extend(body);
            }
            _ => {}
        }
        if init.len() as u64 > HEADER_LIMIT {
            return None;
        }
    }
}

fn sidx_parts(body: &[u8], end: u64) -> Option<Vec<(f64, u64)>> {
    let wide = *body.first()? == 1;
    let scale = f64::from(u32_at(body, 8).filter(|&scale| scale > 0)?);
    let (time, first, mut at) = if wide {
        (u64_at(body, 12)?, u64_at(body, 20)?, 28)
    } else {
        (u64::from(u32_at(body, 12)?), u64::from(u32_at(body, 16)?), 20)
    };
    let count = u32_at(body, at)? & 0xffff;
    at += 4;
    let mut time = time;
    let mut offset = end.checked_add(first)?;
    let mut parts = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let size = u32_at(body, at)?;
        // An index of indexes is left to the ordinary reader.
        if size & 0x8000_0000 != 0 {
            return None;
        }
        parts.push((time as f64 / scale, offset));
        time = time.saturating_add(u64::from(u32_at(body, at + 4)?));
        offset = offset.checked_add(u64::from(size))?;
        at += 12;
    }
    Some(parts)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn atom(kind: &str, body: &[u8]) -> Vec<u8> {
        let mut out = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        out.extend(kind.as_bytes());
        out.extend(body);
        out
    }

    fn header(scale: u32) -> Vec<u8> {
        let mut body = vec![0u8; 12];
        body.extend(scale.to_be_bytes());
        body.extend([0u8; 8]);
        body
    }

    #[test]
    fn the_itunes_tag_gives_priming_and_length() {
        let text = b" 00000000 00000840 000001CA 00000000003F31F6 00000000";
        let data = [&[0u8, 0, 0, 1, 0, 0, 0, 0][..], text].concat();
        let name = [&[0u8; 4][..], b"iTunSMPB"].concat();
        let tag = [atom("name", &name), atom("data", &data)].concat();
        let meta = [vec![0u8; 4], atom("ilst", &atom("----", &tag))].concat();
        let file = atom("moov", &atom("udta", &atom("meta", &meta)));
        assert_eq!(itunes_gapless(&file), Some((0x840, 0x3F31F6)));
        for end in 0..file.len() {
            let _ = itunes_gapless(&file[..end]);
        }
    }

    #[test]
    fn priming_and_length_come_from_the_edit_list() {
        let mut elst = vec![0, 0, 0, 0, 0, 0, 0, 1];
        elst.extend(2_000u32.to_be_bytes());
        elst.extend(1_024u32.to_be_bytes());
        elst.extend([0, 1, 0, 0]);
        let mut hdlr = vec![0u8; 8];
        hdlr.extend(b"soun");
        let mdia = [atom("mdhd", &header(44_100)), atom("hdlr", &hdlr)].concat();
        let trak = [atom("edts", &atom("elst", &elst)), atom("mdia", &mdia)].concat();
        let moov = [atom("mvhd", &header(1_000)), atom("trak", &trak)].concat();
        let file = [atom("ftyp", b"M4A "), atom("moov", &moov)].concat();
        assert_eq!(
            edit_list(&file),
            Some(EditList { media_time: 1_024, timescale: 44_100, duration_media: Some(88_200) })
        );
        // Truncated and hostile input is ignored, never a panic.
        for end in 0..file.len() {
            let _ = edit_list(&file[..end]);
        }
        assert_eq!(edit_list(&[0xff; 64]), None);
    }

    #[test]
    fn edit_duration_keeps_media_time_resolution() {
        // Movie timescale 90 kHz, media timescale 44.1 kHz, duration 90_001
        // ticks (1.000011 s): a millisecond round trip would lose 44 samples.
        let mut elst = vec![0, 0, 0, 0, 0, 0, 0, 1];
        elst.extend(90_001u32.to_be_bytes());
        elst.extend(1_024u32.to_be_bytes());
        elst.extend([0, 1, 0, 0]);
        let mut hdlr = vec![0u8; 8];
        hdlr.extend(b"soun");
        let mdia = [atom("mdhd", &header(44_100)), atom("hdlr", &hdlr)].concat();
        let trak = [atom("edts", &atom("elst", &elst)), atom("mdia", &mdia)].concat();
        let moov = [atom("mvhd", &header(90_000)), atom("trak", &trak)].concat();
        let file = [atom("ftyp", b"M4A "), atom("moov", &moov)].concat();
        let edit = edit_list(&file).unwrap();
        assert_eq!(edit.media_time, 1_024);
        // 90001 * 44100 / 90000 = 44100.49 -> 44100 media units.
        assert_eq!(edit.duration_media, Some(44_100));
        // The old millisecond path gave 1000 ms * 44_100 / 1000 = 44_100 here,
        // but for a shorter edit the difference is real: 89_999 ticks.
        let mut elst = vec![0, 0, 0, 0, 0, 0, 0, 1];
        elst.extend(89_999u32.to_be_bytes());
        elst.extend(0u32.to_be_bytes());
        elst.extend([0, 1, 0, 0]);
        let trak = [atom("edts", &atom("elst", &elst)), atom("mdia", &mdia)].concat();
        let moov = [atom("mvhd", &header(90_000)), atom("trak", &trak)].concat();
        let file = [atom("ftyp", b"M4A "), atom("moov", &moov)].concat();
        let edit = edit_list(&file).unwrap();
        // 89_999 * 44_100 / 90_000 = 44_099.51 -> 44_099 (old path: 999 ms
        // -> 44_055, a loss of 44 samples).
        assert_eq!(edit.duration_media, Some(44_099));
    }
}
