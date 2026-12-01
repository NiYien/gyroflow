// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright © 2022 Adrian <adrian.eddy at gmail>

use std::io::{Read, Result, Seek, SeekFrom};

#[unsafe(no_mangle)]
pub static NvOptimusEnablement: i32 = 1;
#[unsafe(no_mangle)]
pub static AmdPowerXpressRequestHighPerformance: i32 = 1;

pub fn get_video_metadata<T: Read + Seek>(
    stream: &mut T,
    filesize: usize,
    url: &str,
) -> std::result::Result<telemetry_parser::util::VideoMetadata, crate::GyroflowCoreError> {
    let filename = crate::filesystem::get_filename(url);
    let extensions = ["mp4", "mov", "braw", "insv", "360", "mxf", "r3d", "nev"];
    if !extensions
        .into_iter()
        .any(|ext| filename.to_ascii_lowercase().ends_with(ext))
    {
        return Err(crate::GyroflowCoreError::UnsupportedFormat(filename));
    }
    let mut md = telemetry_parser::util::get_video_metadata(stream, filesize)?;
    if filename.to_ascii_lowercase().ends_with(".braw") {
        // Override with structured moov/meta picture_size so long clips or
        // Video Assist recordings are not tripped by last-16KB scans or
        // manufacturer filters in the pinned telemetry-parser revision.
        if let Some((w, h)) = peek_braw_picture_size(stream, filesize as u64) {
            md.width = w as usize;
            md.height = h as usize;
        }
    }
    Ok(md)
}

const MAX_BRAW_META_BOX_SIZE: u64 = 16 * 1024 * 1024;

/// Locate a direct child box matching `target` in `[pos, end)`, returning
/// `(payload_start, payload_len)`.
fn find_mp4_box<T: Read + Seek>(
    stream: &mut T,
    mut pos: u64,
    end: u64,
    target: &[u8; 4],
) -> Option<(u64, u64)> {
    while pos.checked_add(8).is_some_and(|h| h <= end) {
        stream.seek(SeekFrom::Start(pos)).ok()?;
        let mut hdr = [0u8; 8];
        stream.read_exact(&mut hdr).ok()?;
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let typ = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (box_size, header_size) = match size32 {
            0 => (end - pos, 8u64),
            1 => {
                if !pos.checked_add(16).is_some_and(|h| h <= end) {
                    return None;
                }
                let mut large = [0u8; 8];
                stream.read_exact(&mut large).ok()?;
                (u64::from_be_bytes(large), 16u64)
            }
            n => (u64::from(n), 8u64),
        };
        if box_size < header_size {
            return None;
        }
        let box_end = pos.checked_add(box_size).filter(|&b| b <= end)?;
        if &typ == target {
            return Some((pos + header_size, box_size - header_size));
        }
        pos = box_end;
    }
    None
}

/// Parse the next MP4/QTFF box starting at `pos` in `data`, returning
/// `(box_id, payload, next_pos)`.
fn next_mp4_box_slice<'a>(data: &'a [u8], pos: usize) -> Option<([u8; 4], &'a [u8], usize)> {
    let hdr = data.get(pos..pos.checked_add(8)?)?;
    let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let typ = [hdr[4], hdr[5], hdr[6], hdr[7]];
    let (box_size, header_size) = match size32 {
        0 => ((data.len() - pos) as u64, 8u64),
        1 => {
            let large_bytes = data.get(pos + 8..pos.checked_add(16)?)?;
            (u64::from_be_bytes(large_bytes.try_into().ok()?), 16u64)
        }
        n => (u64::from(n), 8u64),
    };
    if box_size < header_size {
        return None;
    }
    let end = (pos as u64)
        .checked_add(box_size)
        .and_then(|v| usize::try_from(v).ok())
        .filter(|&e| e <= data.len())?;
    let payload = &data[pos + header_size as usize..end];
    Some((typ, payload, end))
}

fn find_mp4_box_slice<'a>(data: &'a [u8], target: &[u8; 4]) -> Option<&'a [u8]> {
    let mut pos = 0usize;
    while let Some((typ, payload, next)) = next_mp4_box_slice(data, pos) {
        if &typ == target {
            return Some(payload);
        }
        pos = next;
    }
    None
}

fn decode_qtff_uint(typ: u32, val: &[u8]) -> Option<u64> {
    match typ {
        65 => val.first().and_then(|&b| u64::try_from(b as i8).ok()),
        66 => val.get(..2).and_then(|b| u64::try_from(i16::from_be_bytes([b[0], b[1]])).ok()),
        67 => val.get(..4).and_then(|b| u64::try_from(i32::from_be_bytes([b[0], b[1], b[2], b[3]])).ok()),
        74 => val.get(..8).and_then(|b| u64::try_from(i64::from_be_bytes(b.try_into().ok()?)).ok()),
        75 => val.first().map(|&b| u64::from(b)),
        76 => val.get(..2).map(|b| u64::from(u16::from_be_bytes([b[0], b[1]]))),
        77 => val.get(..4).map(|b| u64::from(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))),
        78 => val.get(..8).and_then(|b| b.try_into().ok().map(u64::from_be_bytes)),
        21 => match val.len() {
            1 => u64::try_from(val[0] as i8).ok(),
            2 => u64::try_from(i16::from_be_bytes([val[0], val[1]])).ok(),
            4 => u64::try_from(i32::from_be_bytes([val[0], val[1], val[2], val[3]])).ok(),
            8 => u64::try_from(i64::from_be_bytes(val.try_into().ok()?)).ok(),
            _ => None,
        },
        22 => match val.len() {
            1 => Some(u64::from(val[0])),
            2 => Some(u64::from(u16::from_be_bytes([val[0], val[1]]))),
            4 => Some(u64::from(u32::from_be_bytes([val[0], val[1], val[2], val[3]]))),
            8 => val.try_into().ok().map(u64::from_be_bytes),
            _ => None,
        },
        23 => val.get(..4).and_then(|b| {
            let v = f64::from(f32::from_be_bytes([b[0], b[1], b[2], b[3]]));
            (v.is_finite() && v >= 0.0 && v <= u64::MAX as f64).then(|| v.round() as u64)
        }),
        24 => val.get(..8).and_then(|b| {
            let v = f64::from_be_bytes(b.try_into().ok()?);
            (v.is_finite() && v >= 0.0 && v <= u64::MAX as f64).then(|| v.round() as u64)
        }),
        _ => None,
    }
}

/// Extract the BRAW SDK decoded picture size from QTFF `moov/meta` (`mdta`
/// keys/ilst), matching Blackmagic RAW SDK 8-pixel rounding and auto-rotation
/// while accepting external Video Assist recordings whose `manufacturer` is
/// the camera maker and `"Blackmagic Design"` is in `encoder_device_manufacturer`.
fn parse_braw_mdta_picture_size(meta_children: &[u8]) -> Option<(u32, u32)> {
    if find_mp4_box_slice(meta_children, b"hdlr").and_then(|h| h.get(8..12)) != Some(b"mdta") {
        return None;
    }
    let keys_box = find_mp4_box_slice(meta_children, b"keys")?;
    let keys_entries = keys_box.get(8..)?;
    let mut keys = Vec::new();
    let mut kpos = 0usize;
    while let Some((_key_ns, key_bytes, next)) = next_mp4_box_slice(keys_entries, kpos) {
        keys.push(std::str::from_utf8(key_bytes).unwrap_or(""));
        kpos = next;
    }

    let ilst_box = find_mp4_box_slice(meta_children, b"ilst")?;
    let mut manufacturer: Option<&str> = None;
    let mut encoder_manufacturer: Option<&str> = None;
    let mut has_braw_key = false;
    let mut crop_size: Option<(f64, f64)> = None;
    let mut rotation: Option<u64> = None;

    let mut ipos = 0usize;
    while let Some((id_bytes, item_payload, next)) = next_mp4_box_slice(ilst_box, ipos) {
        ipos = next;
        let index = u32::from_be_bytes(id_bytes) as usize;
        let Some(key) = index.checked_sub(1).and_then(|i| keys.get(i).copied()) else {
            continue;
        };
        let Some(data_box) = find_mp4_box_slice(item_payload, b"data") else {
            continue;
        };
        if data_box.len() < 8 {
            continue;
        }
        let typ = u32::from_be_bytes([data_box[0], data_box[1], data_box[2], data_box[3]]);
        let val = &data_box[8..];
        match key {
            "manufacturer" if typ == 1 => {
                manufacturer = std::str::from_utf8(val).ok().map(|s| s.trim_end_matches('\0'));
            }
            "encoder_device_manufacturer" if typ == 1 => {
                encoder_manufacturer = std::str::from_utf8(val).ok().map(|s| s.trim_end_matches('\0'));
            }
            "braw_codec_bitrate" | "braw_compression_ratio" => {
                has_braw_key = true;
            }
            "crop_size" if (typ == 70 || typ == 71) && val.len() >= 8 => {
                let cw = f32::from_be_bytes([val[0], val[1], val[2], val[3]]) as f64;
                let ch = f32::from_be_bytes([val[4], val[5], val[6], val[7]]) as f64;
                crop_size = Some((cw, ch));
            }
            "rotation" => {
                rotation = decode_qtff_uint(typ, val);
            }
            _ => {}
        }
    }

    let is_bmd = manufacturer == Some("Blackmagic Design")
        || encoder_manufacturer == Some("Blackmagic Design");
    if !is_bmd || !has_braw_key {
        return None;
    }

    let (cw, ch) = crop_size?;
    if !cw.is_finite() || !ch.is_finite() || cw < 8.0 || ch < 8.0 {
        return None;
    }
    let pw = ((cw as u64) / 8) * 8;
    let ph = ((ch as u64) / 8) * 8;
    let (pw, ph) = if matches!(rotation, Some(90 | 270)) { (ph, pw) } else { (pw, ph) };
    let w = u32::try_from(pw).ok().filter(|&v| v > 0)?;
    let h = u32::try_from(ph).ok().filter(|&v| v > 0)?;
    Some((w, h))
}

fn parse_braw_movie_meta_picture_size<T: Read + Seek>(
    stream: &mut T,
    moov_start: u64,
    moov_end: u64,
) -> Option<(u32, u32)> {
    let mut pos = moov_start;
    while let Some((payload_start, payload_len)) = find_mp4_box(stream, pos, moov_end, b"meta") {
        pos = payload_start.checked_add(payload_len)?;
        if payload_len > MAX_BRAW_META_BOX_SIZE || payload_len < 8 {
            continue;
        }
        let len = usize::try_from(payload_len).ok()?;
        let mut meta = vec![0u8; len];
        stream.seek(SeekFrom::Start(payload_start)).ok()?;
        stream.read_exact(&mut meta).ok()?;
        let children = if find_mp4_box_slice(&meta, b"hdlr").is_some() {
            &meta[..]
        } else if meta.len() > 4 && meta[..4] == [0, 0, 0, 0] {
            &meta[4..]
        } else {
            continue;
        };
        if let Some(size) = parse_braw_mdta_picture_size(children) {
            return Some(size);
        }
    }
    None
}

fn parse_mp4_video_tkhd_size<T: Read + Seek>(
    stream: &mut T,
    moov_start: u64,
    moov_end: u64,
) -> Option<(u32, u32)> {
    let mut pos = moov_start;
    while let Some((trak_start, trak_len)) = find_mp4_box(stream, pos, moov_end, b"trak") {
        let trak_end = trak_start.checked_add(trak_len)?;
        pos = trak_end;
        let Some((mdia_start, mdia_len)) = find_mp4_box(stream, trak_start, trak_end, b"mdia") else {
            continue;
        };
        let mdia_end = mdia_start.checked_add(mdia_len)?;
        let Some((hdlr_start, hdlr_len)) = find_mp4_box(stream, mdia_start, mdia_end, b"hdlr") else {
            continue;
        };
        if hdlr_len < 12 {
            continue;
        }
        let mut hdlr_head = [0u8; 12];
        stream.seek(SeekFrom::Start(hdlr_start)).ok()?;
        stream.read_exact(&mut hdlr_head).ok()?;
        if &hdlr_head[8..12] != b"vide" {
            continue;
        }
        let Some((tkhd_start, tkhd_len)) = find_mp4_box(stream, trak_start, trak_end, b"tkhd") else {
            continue;
        };
        let read_len = usize::try_from(tkhd_len.min(96)).ok()?;
        if read_len < 84 {
            continue;
        }
        let mut tkhd = [0u8; 96];
        stream.seek(SeekFrom::Start(tkhd_start)).ok()?;
        stream.read_exact(&mut tkhd[..read_len]).ok()?;
        let (w, h) = match tkhd[0] {
            0 => (
                u32::from_be_bytes([tkhd[76], tkhd[77], tkhd[78], tkhd[79]]) >> 16,
                u32::from_be_bytes([tkhd[80], tkhd[81], tkhd[82], tkhd[83]]) >> 16,
            ),
            1 if read_len >= 96 => (
                u32::from_be_bytes([tkhd[88], tkhd[89], tkhd[90], tkhd[91]]) >> 16,
                u32::from_be_bytes([tkhd[92], tkhd[93], tkhd[94], tkhd[95]]) >> 16,
            ),
            _ => continue,
        };
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    None
}

/// Read the BRAW SDK decoded picture dimensions directly from `moov/meta`
/// without scanning large video sample tables.
pub fn peek_braw_picture_size<T: Read + Seek>(stream: &mut T, filesize: u64) -> Option<(u32, u32)> {
    if filesize < 8 {
        return None;
    }
    let (moov_start, moov_len) = find_mp4_box(stream, 0, filesize, b"moov")?;
    let moov_end = moov_start.checked_add(moov_len)?;
    parse_braw_movie_meta_picture_size(stream, moov_start, moov_end)
}

/// Read BRAW container dimensions from `moov/meta` (`crop_size` rounded and
/// rotated), falling back to the video track's `tkhd` dimensions if `moov/meta`
/// has no usable BRAW crop metadata.
pub fn peek_braw_source_size<T: Read + Seek>(stream: &mut T, filesize: u64) -> Option<(u32, u32)> {
    if filesize < 8 {
        return None;
    }
    let (moov_start, moov_len) = find_mp4_box(stream, 0, filesize, b"moov")?;
    let moov_end = moov_start.checked_add(moov_len)?;
    parse_braw_movie_meta_picture_size(stream, moov_start, moov_end)
        .or_else(|| parse_mp4_video_tkhd_size(stream, moov_start, moov_end))
}

pub fn compress_to_base91<T>(value: &T) -> Option<String>
where
    T: serde::Serialize,
{
    use std::io::Write;

    let data = bincode::serde::encode_to_vec(value, bincode::config::legacy()).ok()?;
    let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    e.write_all(&data).ok()?;
    let compressed = e.finish().ok()?;

    String::from_utf8(base91::slice_encode(&compressed)).ok()
}

pub fn decompress_from_base91(base91: &str) -> Option<Vec<u8>> {
    use std::io::Read;
    if base91.is_empty() {
        return None;
    }

    let compressed = base91::slice_decode(base91.as_bytes());
    let mut e = flate2::read::ZlibDecoder::new(&compressed[..]);

    let mut decompressed = Vec::new();
    e.read_to_end(&mut decompressed).ok()?;
    Some(decompressed)
}

pub fn compress_to_base91_cbor<T>(value: &T) -> Option<String>
where
    T: serde::Serialize,
{
    use std::io::Write;

    let mut data = Vec::<u8>::new();
    ciborium::into_writer(value, &mut data).ok()?;
    let mut e = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    e.write_all(&data).ok()?;
    let compressed = e.finish().ok()?;

    String::from_utf8(base91::slice_encode(&compressed)).ok()
}

pub fn decompress_from_base91_cbor<'de, T>(base91: &str) -> Result<T>
where
    T: serde::de::DeserializeOwned,
{
    use std::io::Read;
    if base91.is_empty() {
        return Err(std::io::ErrorKind::NotFound.into());
    }

    let compressed = base91::slice_decode(base91.as_bytes());
    let mut e = flate2::read::ZlibDecoder::new(&compressed[..]);

    let mut decompressed = Vec::new();
    e.read_to_end(&mut decompressed)?;
    ciborium::from_reader(std::io::Cursor::new(decompressed))
        .map_err(|x| std::io::Error::new(std::io::ErrorKind::Other, format!("{x:?}")))
}

use std::collections::BTreeMap;
pub trait MapClosest<V> {
    fn get_closest(&self, key: &i64, max_diff: i64) -> Option<&V>;
}
impl<V> MapClosest<V> for BTreeMap<i64, V> {
    fn get_closest(&self, key: &i64, max_diff: i64) -> Option<&V> {
        if self.is_empty() {
            return None;
        };
        if self.contains_key(key) {
            return self.get(key);
        };

        let r1 = self.range(..key);
        let mut r2 = self.range(key..);

        let f = r1.last();
        let b = r2.next();
        let bd = (key - b.map(|v| *v.0).unwrap_or(-99999)).abs();
        let fd = (key - f.map(|v| *v.0).unwrap_or(-99999)).abs();

        // Tie-break to b on equality so a key that lands exactly between two
        // entries (bd == fd) still resolves instead of returning None. Real
        // trigger: lens_params at half the video frame rate (e.g. 25 Hz
        // entries + 50 fps video) — every other frame timestamp falls on a
        // midpoint, and a strict `<` on both sides drops the entire odd-frame
        // stream back to caller defaults.
        if b.is_some() && bd < max_diff && bd <= fd {
            Some(b.unwrap().1)
        } else if f.is_some() && fd < max_diff {
            Some(f.unwrap().1)
        } else {
            None
        }
    }
}
pub fn merge_json(a: &mut serde_json::Value, b: &serde_json::Value) {
    use serde_json::Value;
    match (a, b) {
        (Value::Object(a), &Value::Object(ref b)) => {
            for (k, v) in b {
                merge_json(a.entry(k).or_insert(Value::Null), v);
            }
        }
        (Value::Array(a), &Value::Array(ref b)) => {
            a.extend(b.clone());
        }
        (Value::Array(a), &Value::Object(ref b)) => {
            a.extend([Value::Object(b.clone())]);
        }
        (a, b) => {
            *a = b.clone();
        }
    }
}

pub fn init_telemetry_parser() {
    use telemetry_parser::filesystem as tp_fs;
    fn telemetry_parser_open_file(path: &str) -> std::io::Result<tp_fs::FileWrapper> {
        match crate::filesystem::open_file(path, false, false) {
            Ok(file) => {
                let size = file.size;
                return Ok(tp_fs::FileWrapper {
                    file: Box::new(file),
                    size,
                });
            }
            Err(e) => {
                log::error!("Failed to open file: {e:?}");
                return Err(std::io::Error::new(std::io::ErrorKind::Other, e));
            }
        }
    }

    static TP_INITED: std::sync::Once = std::sync::Once::new();
    TP_INITED.call_once(|| unsafe {
        tp_fs::set_filesystem_functions(tp_fs::FilesystemFunctions {
            get_filename: crate::filesystem::get_filename,
            get_folder: crate::filesystem::get_folder,
            list_folder: crate::filesystem::list_folder,
            open_file: telemetry_parser_open_file,
        });
    });
}

pub fn map_coord<T>(x: T, in_min: T, in_max: T, out_min: T, out_max: T) -> T
where
    T: std::ops::Sub<Output = T>
        + std::ops::Mul<Output = T>
        + std::ops::Div<Output = T>
        + std::ops::Add<Output = T>
        + Copy,
{
    return (x - in_min) * (out_max - out_min) / (in_max - in_min) + out_min;
}

/*
pub fn rename_calib_videos() {
    use telemetry_parser::Input;
    use walkdir::WalkDir;
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;
    use crate::CameraIdentifier;
    WalkDir::new("G:/clips/calibration/GoPro/Hero11/").into_iter().for_each(|e| {
        if let Ok(entry) = e {
            let f_name = entry.path().to_string_lossy().replace('\\', "/");
            if f_name.ends_with(".MP4") {
                let (w, h, fps, _dur) = get_video_metadata(&f_name).unwrap();
                let mut stream = File::open(&f_name).unwrap();
                let filesize = stream.metadata().unwrap().len() as usize;

                let input = Input::from_stream(&mut stream, filesize, &f_name, |_|(), Arc::new(AtomicBool::new(false))).unwrap();

                let camera_identifier = CameraIdentifier::from_telemetry_parser(&input, w as usize, h as usize, fps);
                if let Ok(id) = camera_identifier {
                    let mut add = 0;
                    let mut adds = String::new();
                    loop {
                        let path = std::path::Path::new(&f_name).with_file_name(format!("{}{}.mp4", id.identifier, adds));
                        if path.exists() {
                            add += 1;
                            adds = format!(" - {}", add);
                            continue;
                        }
                        let _ = std::fs::rename(std::path::Path::new(&f_name), path);
                        break;
                    }
                    println!("{}: {}", f_name, id.identifier);
                } else {
                    println!("ERROR UNKNOWN ID {}", f_name);
                }
            }
        }
    });
}
*/

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn atom(name: &[u8; 4], payload: Vec<u8>) -> Vec<u8> {
        [((payload.len() + 8) as u32).to_be_bytes().as_slice(), name, &payload].concat()
    }

    fn atom64(name: &[u8; 4], payload: Vec<u8>) -> Vec<u8> {
        [
            1u32.to_be_bytes().as_slice(),
            name,
            &((payload.len() + 16) as u64).to_be_bytes(),
            &payload,
        ]
        .concat()
    }

    fn tkhd_v0(w: u32, h: u32) -> Vec<u8> {
        let mut tkhd = vec![0u8; 84];
        tkhd[3] = 3;
        tkhd[12..16].copy_from_slice(&1u32.to_be_bytes());
        tkhd[20..24].copy_from_slice(&1001u32.to_be_bytes());
        for offset in [40, 56] {
            tkhd[offset..offset + 4].copy_from_slice(&65536u32.to_be_bytes());
        }
        tkhd[72..76].copy_from_slice(&0x40000000u32.to_be_bytes());
        tkhd[76..80].copy_from_slice(&(w << 16).to_be_bytes());
        tkhd[80..84].copy_from_slice(&(h << 16).to_be_bytes());
        tkhd
    }

    fn tkhd_v1(w: u32, h: u32) -> Vec<u8> {
        let mut tkhd = vec![0u8; 96];
        tkhd[0] = 1;
        tkhd[3] = 3;
        tkhd[20..24].copy_from_slice(&1u32.to_be_bytes());
        tkhd[32..36].copy_from_slice(&1001u64.to_be_bytes()[4..8]);
        for offset in [52, 68] {
            tkhd[offset..offset + 4].copy_from_slice(&65536u32.to_be_bytes());
        }
        tkhd[84..88].copy_from_slice(&0x40000000u32.to_be_bytes());
        tkhd[88..92].copy_from_slice(&(w << 16).to_be_bytes());
        tkhd[92..96].copy_from_slice(&(h << 16).to_be_bytes());
        tkhd
    }

    fn mvhd_box() -> Vec<u8> {
        let mut mvhd = vec![0u8; 100];
        mvhd[12..16].copy_from_slice(&60000u32.to_be_bytes());
        mvhd[16..20].copy_from_slice(&60000u32.to_be_bytes());
        atom(b"mvhd", mvhd)
    }

    fn video_trak_with_tkhd(tkhd: Vec<u8>) -> Vec<u8> {
        let mut mdhd = vec![0u8; 24];
        mdhd[12..16].copy_from_slice(&50u32.to_be_bytes());
        mdhd[16..20].copy_from_slice(&100u32.to_be_bytes());
        let mut hdlr = vec![0u8; 25];
        hdlr[8..12].copy_from_slice(b"vide");
        let mdia = atom(b"mdia", [atom(b"mdhd", mdhd), atom(b"hdlr", hdlr)].concat());
        atom(b"trak", [atom(b"tkhd", tkhd), mdia].concat())
    }

    fn qtff_mdta_meta(entries: &[(&str, u32, Vec<u8>)]) -> Vec<u8> {
        let mut hdlr = vec![0u8; 25];
        hdlr[8..12].copy_from_slice(b"mdta");

        let mut keys_payload = vec![0u8; 8];
        keys_payload[4..8].copy_from_slice(&(entries.len() as u32).to_be_bytes());
        for (k, _, _) in entries {
            keys_payload.extend(atom(b"mdta", k.as_bytes().to_vec()));
        }

        let mut ilst_payload = Vec::new();
        for (i, (_, typ, val)) in entries.iter().enumerate() {
            let mut data_payload = Vec::with_capacity(8 + val.len());
            data_payload.extend(typ.to_be_bytes());
            data_payload.extend(0u32.to_be_bytes());
            data_payload.extend(val);
            let data_box = atom(b"data", data_payload);
            let item_id = ((i + 1) as u32).to_be_bytes();
            ilst_payload.extend(atom(&item_id, data_box));
        }

        atom(
            b"meta",
            [atom(b"hdlr", hdlr), atom(b"keys", keys_payload), atom(b"ilst", ilst_payload)].concat(),
        )
    }

    fn crop_size_val(w: f32, h: f32) -> Vec<u8> {
        [w.to_be_bytes(), h.to_be_bytes()].concat()
    }

    fn mp4_with_moov(pre_moov: Vec<u8>, moov_children: Vec<u8>, trailing: Vec<u8>) -> Vec<u8> {
        [
            atom(b"ftyp", b"isom\0\0\0\0isom".to_vec()),
            pre_moov,
            atom(b"moov", moov_children),
            trailing,
        ]
        .concat()
    }

    #[test]
    fn video_assist_s1h_braw_ignores_last16kb_and_reads_crop_size() {
        let meta = qtff_mdta_meta(&[
            ("manufacturer", 1, b"Panasonic".to_vec()),
            ("encoder_device_manufacturer", 1, b"Blackmagic Design".to_vec()),
            ("braw_compression_ratio", 1, b"12:1".to_vec()),
            ("crop_size", 70, crop_size_val(3536.0, 2656.0)),
        ]);
        // Exceed 16 KB after `meta` inside `moov` so tail heuristics miss `meta`.
        let padding_box = atom(b"free", vec![0u8; 24 * 1024]);
        let bytes_clean = mp4_with_moov(
            Vec::new(),
            [mvhd_box(), video_trak_with_tkhd(tkhd_v0(3600, 2700)), meta, padding_box].concat(),
            Vec::new(),
        );
        let bytes_with_trailing = [bytes_clean.as_slice(), b"stale_card_bytes_after_moov"].concat();
        let trailing_len = bytes_with_trailing.len() as u64;
        let mut trailing_cursor = Cursor::new(bytes_with_trailing);

        assert_eq!(peek_braw_picture_size(&mut trailing_cursor, trailing_len), Some((3536, 2656)));
        assert_eq!(peek_braw_source_size(&mut trailing_cursor, trailing_len), Some((3536, 2656)));

        // `telemetry_parser::util::parse_mp4` only strips trailing non-box bytes for >10 MB files.
        let clean_len = bytes_clean.len();
        let mut clean_cursor = Cursor::new(bytes_clean);
        let md = get_video_metadata(&mut clean_cursor, clean_len, "file:///Clip_0041.braw").unwrap();
        assert_eq!((md.width, md.height), (3536, 2656));
    }

    #[test]
    fn native_braw_rounds_crop_size_to_multiple_of_8_over_larger_tkhd() {
        let meta = qtff_mdta_meta(&[
            ("manufacturer", 1, b"Blackmagic Design".to_vec()),
            ("braw_codec_bitrate", 77, 100u32.to_be_bytes().to_vec()),
            ("crop_size", 71, crop_size_val(2868.0, 1512.0)),
        ]);
        let bytes = mp4_with_moov(
            Vec::new(),
            [mvhd_box(), video_trak_with_tkhd(tkhd_v0(2912, 1528)), meta].concat(),
            Vec::new(),
        );
        let len = bytes.len() as u64;
        let mut cursor = Cursor::new(bytes);

        assert_eq!(peek_braw_source_size(&mut cursor, len), Some((2864, 1512)));
    }

    #[test]
    fn rotated_braw_swaps_90_and_270_and_preserves_180() {
        for (rot, expected) in [(90u32, (2656, 3536)), (270u32, (2656, 3536)), (180u32, (3536, 2656))] {
            let meta = qtff_mdta_meta(&[
                ("manufacturer", 1, b"Blackmagic Design".to_vec()),
                ("braw_compression_ratio", 1, b"8:1".to_vec()),
                ("crop_size", 70, crop_size_val(3536.0, 2656.0)),
                ("rotation", 77, rot.to_be_bytes().to_vec()),
            ]);
            let bytes = mp4_with_moov(
                Vec::new(),
                [mvhd_box(), video_trak_with_tkhd(tkhd_v0(3536, 2656)), meta].concat(),
                Vec::new(),
            );
            let len = bytes.len() as u64;
            let mut cursor = Cursor::new(bytes);
            assert_eq!(peek_braw_source_size(&mut cursor, len), Some(expected), "rot={rot}");
        }
    }

    #[test]
    fn skips_64bit_mdat_and_non_mdta_meta_before_braw_mdta() {
        let mdat64 = atom64(b"mdat", vec![0xAA; 64]);
        let non_mdta_hdlr = {
            let mut hdlr = vec![0u8; 25];
            hdlr[8..12].copy_from_slice(b"mdir");
            atom(b"meta", [vec![0u8; 4], atom(b"hdlr", hdlr)].concat())
        };
        let mdta = qtff_mdta_meta(&[
            ("encoder_device_manufacturer", 1, b"Blackmagic Design".to_vec()),
            ("braw_compression_ratio", 1, b"5:1".to_vec()),
            ("crop_size", 70, crop_size_val(3536.0, 2656.0)),
        ]);
        let bytes = mp4_with_moov(
            mdat64,
            [mvhd_box(), non_mdta_hdlr, video_trak_with_tkhd(tkhd_v0(1920, 1080)), mdta].concat(),
            Vec::new(),
        );
        let len = bytes.len() as u64;
        let mut cursor = Cursor::new(bytes);
        assert_eq!(peek_braw_source_size(&mut cursor, len), Some((3536, 2656)));
    }

    #[test]
    fn invalid_crop_size_or_non_braw_meta_falls_back_to_tkhd_v0_and_v1() {
        for bad_crop in [crop_size_val(0.0, 2656.0), crop_size_val(4.0, 2656.0)] {
            let meta = qtff_mdta_meta(&[
                ("manufacturer", 1, b"Blackmagic Design".to_vec()),
                ("braw_compression_ratio", 1, b"12:1".to_vec()),
                ("crop_size", 70, bad_crop),
            ]);
            let bytes = mp4_with_moov(
                Vec::new(),
                [mvhd_box(), video_trak_with_tkhd(tkhd_v0(3536, 2656)), meta].concat(),
                Vec::new(),
            );
            let len = bytes.len() as u64;
            let mut cursor = Cursor::new(bytes);
            assert_eq!(peek_braw_picture_size(&mut cursor, len), None);
            assert_eq!(peek_braw_source_size(&mut cursor, len), Some((3536, 2656)));
        }

        let non_braw_meta = qtff_mdta_meta(&[
            ("manufacturer", 1, b"Panasonic".to_vec()),
            ("crop_size", 70, crop_size_val(1280.0, 720.0)),
        ]);
        let bytes_v1 = mp4_with_moov(
            Vec::new(),
            [mvhd_box(), video_trak_with_tkhd(tkhd_v1(4096, 2160)), non_braw_meta].concat(),
            Vec::new(),
        );
        let len_v1 = bytes_v1.len() as u64;
        let mut cursor_v1 = Cursor::new(bytes_v1);
        assert_eq!(peek_braw_picture_size(&mut cursor_v1, len_v1), None);
        assert_eq!(peek_braw_source_size(&mut cursor_v1, len_v1), Some((4096, 2160)));
    }

    #[test]
    fn unusable_bytes_and_zero_tkhd_return_none() {
        let short = b"BRAW".to_vec();
        let short_len = short.len() as u64;
        assert_eq!(peek_braw_source_size(&mut Cursor::new(short), short_len), None);

        let zero_tkhd = mp4_with_moov(
            Vec::new(),
            [mvhd_box(), video_trak_with_tkhd(tkhd_v0(0, 2656))].concat(),
            Vec::new(),
        );
        let zero_len = zero_tkhd.len() as u64;
        assert_eq!(peek_braw_source_size(&mut Cursor::new(zero_tkhd), zero_len), None);

        let zero_tkhd_h = mp4_with_moov(
            Vec::new(),
            [mvhd_box(), video_trak_with_tkhd(tkhd_v0(3536, 0))].concat(),
            Vec::new(),
        );
        let zero_h_len = zero_tkhd_h.len() as u64;
        assert_eq!(peek_braw_source_size(&mut Cursor::new(zero_tkhd_h), zero_h_len), None);
    }
}
