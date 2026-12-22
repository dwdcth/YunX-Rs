//! 纯 Rust ISO BMFF 分片 MP4 解析与重封装（DashMuxer.kt 的 Rust 移植）。
//!
//! ⚠️ `mux` / `mux_to_path` / `dash_merged_file_name` 签名已冻结（下载引擎依赖）。
//!
//! 用途：哔哩哔哩的高清是 **DASH 音视频分离**的两路流（视频 `.m4s` + 音频 `.m4s`），
//! 各自下载完必须合轨才是一个能播放的文件；微博动图则是 QuickTime 封装（`.mov`），
//! 内嵌到动态照片前需要换成标准 mp4 容器。
//!
//! ★ 为什么自己解析而不是用现成库：读分片 MP4 时**只认 trun 里的逐样本时长**的解析器
//!   会把时长放在 `tfhd` 的 `default_sample_duration`（音频甚至只放在 `mvex/trex`）里的
//!   B 站流重建出全 0 的 `stts`。这里自己解析 moof/trun/tfhd/tfdt/trex，把每个样本的
//!   （文件偏移、大小、时长、CTO、是否关键帧）如实取出来，再自己写 `moov` + `mdat`，
//!   产物与源流的时间轴逐样本一致。
//!
//! ★★ 关键修复（对应提交 5aa3904 / DashMuxQianziwenTest）：`tfhd` 的
//!   `default_sample_size`（flag 0x10）必须**在** `default_sample_flags`（flag 0x20）
//!   **之前**解析 —— ISO 14496-12 §8.8.7 的字段顺序是 duration → size → flags。
//!   顺序写反时，当 moof 只带 default-sample-flags(0x20)，flags 值（如关键帧标志
//!   0x02000000）会被当成每样本 33MB 的 size，样本偏移一路累计飞出文件尾
//!   （「样本读取越界 offset=8289386」）。

use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

/// ISO BMFF 的轨道类型：视频 / 声音（hdlr box 的 handlerType）。
const HANDLER_VIDEO: &str = "vide";
const HANDLER_AUDIO: &str = "soun";

/// 成品 mvhd/tkhd 用的时间刻度（源文件基本都是 1000，编辑列表也是按它记的）。
const MOVIE_TIMESCALE: i64 = 1000;

/// DASH 合轨产物文件名：`dash_merged_{id}.mp4`（对齐 DashMuxer.dashMergedFileName）。
///
/// 必须带 `.mp4` 后缀：ffmpeg 以 `-c copy` 重封装时没有显式传 `-f`，完全依赖输出扩展名
/// 推断封装格式；无后缀路径会被判为 `-22 Invalid argument`（issue #125）。
pub fn dash_merged_file_name(id: i64) -> String {
    format!("dash_merged_{id}.mp4")
}

trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}

/// 一个轨道从 `.m4s` 里读出来的全部信息（对齐 Kotlin TrackData）。
struct TrackData {
    handler: String,
    timescale: i64,
    /// 源 `mvhd` 的时间刻度（elst 段时长换算用）。
    source_movie_timescale: i64,
    /// 原始 `stsd` box（含 box 头）：里面带着 avcC / hvcC / esds，原样搬运。
    stsd: Vec<u8>,
    matrix: Option<Vec<u8>>,
    width: f64,
    height: f64,
    language: String,
    /// 每个样本的时长（轨道时间刻度）。
    durations: Vec<i64>,
    /// 每个样本在源文件里的绝对偏移。
    offsets: Vec<i64>,
    /// 每个样本的字节数。
    sizes: Vec<i64>,
    /// 合成时间偏移的游程「(样本数, 偏移)」，写 ctts 用。
    cts_runs: Vec<(i64, i64)>,
    /// 关键帧序号（从 1 开始）。
    sync: Vec<i64>,
    /// 源 `elst` 条目「(段时长@源 mvhd 刻度, 媒体时间, 播放速率 16.16)」。
    edits: Vec<(i64, i64, i64)>,
    trex_duration: i64,
    trex_size: i64,
    trex_flags: i32,
    /// 源文件句柄：合轨时按 offset 逐样本搬运。
    source: Box<dyn ReadSeek + Send>,
}

impl TrackData {
    fn total_duration(&self) -> i64 {
        self.durations.iter().sum()
    }
}

/// 把视频轨 + 音轨两个 fMP4 合并重封装为一个普通 MP4 字节流（内存版，测试/小文件用）。
pub fn mux(video: &[u8], audio: &[u8]) -> crate::ApiResult<Vec<u8>> {
    if video.is_empty() || audio.is_empty() {
        return Err("合轨输入缺失或为空".into());
    }
    let mut video_track = parse_track(
        Box::new(std::io::Cursor::new(video.to_vec())),
        HANDLER_VIDEO,
    )
    .ok_or("合轨失败：两路必须都是可分片解析的 MP4（视频轨缺失）")?;
    let mut audio_track = parse_track(
        Box::new(std::io::Cursor::new(audio.to_vec())),
        HANDLER_AUDIO,
    )
    .ok_or("合轨失败：两路必须都是可分片解析的 MP4（音轨缺失）")?;
    if video_track.durations.is_empty() || audio_track.durations.is_empty() {
        return Err("合轨失败：样本为空".into());
    }
    let mut out = Vec::new();
    write_tracks(&mut [&mut video_track, &mut audio_track], &mut out)
        .map_err(|e| format!("合轨异常：{e}"))?;
    Ok(out)
}

/// 便捷入口：读两个文件 → 合并 → 写出（返回产物路径语义由调用方落库）。
pub fn mux_to_path(video_path: &Path, audio_path: &Path, out_path: &Path) -> crate::ApiResult<()> {
    let video_len = video_path.metadata().map(|m| m.len()).unwrap_or(0);
    let audio_len = audio_path.metadata().map(|m| m.len()).unwrap_or(0);
    if video_len == 0 || audio_len == 0 {
        return Err("合轨输入缺失或为空".into());
    }
    let open = |p: &Path| -> crate::ApiResult<Box<dyn ReadSeek + Send>> {
        Ok(Box::new(
            std::fs::File::open(p).map_err(|e| format!("打开 {} 失败：{e}", p.display()))?,
        ))
    };
    let mut video_track =
        parse_track(open(video_path)?, HANDLER_VIDEO)
            .ok_or("合轨失败：两路必须都是可分片解析的 MP4（视频轨缺失）")?;
    let mut audio_track =
        parse_track(open(audio_path)?, HANDLER_AUDIO)
            .ok_or("合轨失败：两路必须都是可分片解析的 MP4（音轨缺失）")?;
    if video_track.durations.is_empty() || audio_track.durations.is_empty() {
        return Err("合轨失败：样本为空".into());
    }
    if let Some(parent) = out_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = std::fs::File::create(out_path).map_err(|e| format!("创建输出失败：{e}"))?;
    let mut writer = std::io::BufWriter::with_capacity(1 << 20, file);
    let result = write_tracks(&mut [&mut video_track, &mut audio_track], &mut writer);
    match result {
        Ok(()) => {
            writer.flush().ok();
            if out_path.metadata().map(|m| m.len()).unwrap_or(0) == 0 {
                let _ = std::fs::remove_file(out_path);
                return Err("合轨产物为空".into());
            }
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(out_path);
            Err(format!("合轨异常：{e}"))
        }
    }
}

/// 把任意 MP4/MOV 重新封装成 MP4（微博动图 `.mov` 用）。
/// 非分片结构（没有 moof）时当前版本返回 false，由调用方用原文件降级重试。
pub(crate) fn remux_to_mp4(input: &Path, out: &Path) -> bool {
    let len = input.metadata().map(|m| m.len()).unwrap_or(0);
    if len == 0 {
        return false;
    }
    let Ok(file) = std::fs::File::open(input) else {
        return false;
    };
    let Some(mut track) = parse_track(Box::new(file), "") else {
        return false;
    };
    if track.durations.is_empty() {
        return false;
    }
    let Ok(out_file) = std::fs::File::create(out) else {
        return false;
    };
    let mut writer = std::io::BufWriter::with_capacity(1 << 20, out_file);
    write_tracks(&mut [&mut track], &mut writer).is_ok()
}

// ---------------------------------------------------------------------------
// 分片 MP4 解析
// ---------------------------------------------------------------------------

/// 解析一个分片 MP4；不是分片结构（没有 moof）或轨道类型不符时返回 None。
/// `expect_handler` 为空串时接受任意轨道（remux 用）。
fn parse_track(mut source: Box<dyn ReadSeek + Send>, expect_handler: &str) -> Option<TrackData> {
    let length = source.seek(SeekFrom::End(0)).ok()?;
    source.seek(SeekFrom::Start(0)).ok()?;
    let mut t = TrackData {
        handler: String::new(),
        timescale: 0,
        source_movie_timescale: MOVIE_TIMESCALE,
        stsd: Vec::new(),
        matrix: None,
        width: 0.0,
        height: 0.0,
        language: "und".to_string(),
        durations: Vec::new(),
        offsets: Vec::new(),
        sizes: Vec::new(),
        cts_runs: Vec::new(),
        sync: Vec::new(),
        edits: Vec::new(),
        trex_duration: 0,
        trex_size: 0,
        trex_flags: 0,
        source,
    };
    // 第一趟：找出 moov 与统计 moof
    let mut moov: Option<Vec<u8>> = None;
    let mut moof_count = 0usize;
    let mut tops = Vec::new();
    let mut pos = 0u64;
    while pos + 8 <= length {
        let mut head = [0u8; 16];
        read_at(t.source.as_mut(), pos, &mut head)?;
        let mut size = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as u64;
        let typ = String::from_utf8_lossy(&head[4..8]).to_string();
        if size == 1 {
            if pos + 16 > length {
                break;
            }
            size = u64::from_be_bytes(head[8..16].try_into().unwrap());
        } else if size == 0 {
            size = length - pos;
        }
        if size == 0 {
            break;
        }
        tops.push((typ.clone(), pos, size));
        if typ == "moov" && size <= u32::MAX as u64 {
            let mut bytes = vec![0u8; size as usize];
            read_at(t.source.as_mut(), pos, &mut bytes)?;
            moov = Some(bytes);
        } else if typ == "moof" {
            moof_count += 1;
        }
        pos += size;
    }
    let moov = moov?;
    if moof_count == 0 {
        return None;
    }
    read_moov(&mut t, &moov)?;
    if !expect_handler.is_empty() && t.handler != expect_handler {
        return None;
    }
    // 第二趟：逐个 moof 读样本表
    for (typ, offset, size) in tops {
        if typ != "moof" || size > u32::MAX as u64 {
            continue;
        }
        let mut buf = vec![0u8; size as usize];
        read_at(t.source.as_mut(), offset, &mut buf)?;
        read_moof(&mut t, &buf, offset as i64);
    }
    Some(t)
}

/// 在（Read + Seek）源上按绝对偏移读满一段。
fn read_at(src: &mut dyn ReadSeek, offset: u64, buf: &mut [u8]) -> Option<()> {
    src.seek(SeekFrom::Start(offset)).ok()?;
    src.read_exact(buf).ok()
}

fn read_moov(t: &mut TrackData, moov: &[u8]) -> Option<()> {
    let trak = find_box(moov, 8, moov.len(), "trak")?;
    let tkhd = find_box(moov, trak.body, trak.end, "tkhd")?;
    let mdia = find_box(moov, trak.body, trak.end, "mdia")?;
    let mdhd = find_box(moov, mdia.body, mdia.end, "mdhd")?;
    let hdlr = find_box(moov, mdia.body, mdia.end, "hdlr")?;
    let minf = find_box(moov, mdia.body, mdia.end, "minf")?;
    let stbl = find_box(moov, minf.body, minf.end, "stbl")?;
    let stsd_box = find_box(moov, stbl.body, stbl.end, "stsd")?;

    t.stsd = moov[stsd_box.start..stsd_box.end].to_vec();
    t.handler = String::from_utf8_lossy(&moov[hdlr.body + 8..hdlr.body + 12]).to_string();

    let mdhd_version = moov[mdhd.body] as u32;
    if mdhd_version == 1 {
        t.timescale = u32_at(moov, mdhd.body + 20);
        t.language = language_of(moov, mdhd.body + 32);
    } else {
        t.timescale = u32_at(moov, mdhd.body + 12);
        t.language = language_of(moov, mdhd.body + 20);
    }

    let tkhd_version = moov[tkhd.body] as u32;
    // tkhd: version/flags(4) + 3×时间字段 + track_ID + reserved + duration + reserved(8)
    //       + layer/alt_group/volume/reserved(8) → 矩阵起始位置 v0=40 / v1=52
    let matrix_offset = tkhd.body + if tkhd_version == 1 { 52 } else { 40 };
    t.matrix = Some(moov[matrix_offset..matrix_offset + 36].to_vec());
    t.width = u32_at(moov, matrix_offset + 36) as f64 / 65536.0;
    t.height = u32_at(moov, matrix_offset + 40) as f64 / 65536.0;

    if let Some(edts) = find_box(moov, trak.body, trak.end, "edts")
        && let Some(elst) = find_box(moov, edts.body, edts.end, "elst")
    {
        let version = moov[elst.body] as u32;
        let count = i32_at(moov, elst.body + 4);
        let mut i = elst.body + 8;
        for _ in 0..count.max(0) {
            if version == 1 {
                if i + 16 > elst.end {
                    break;
                }
                let segment = i64_at(moov, i);
                let media_time = i64_at(moov, i + 8);
                i += 16;
                let rate = i32_at(moov, i);
                i += 4;
                t.edits.push((segment, media_time, rate as i64));
            } else {
                if i + 8 > elst.end {
                    break;
                }
                let segment = u32_at(moov, i);
                let media_time = i32_at(moov, i + 4) as i64;
                i += 8;
                let rate = i32_at(moov, i);
                i += 4;
                t.edits.push((segment, media_time, rate as i64));
            }
        }
    }

    if let Some(mvhd) = find_box(moov, 8, moov.len(), "mvhd") {
        let version = moov[mvhd.body] as u32;
        t.source_movie_timescale = if version == 1 {
            u32_at(moov, mvhd.body + 20)
        } else {
            u32_at(moov, mvhd.body + 12)
        };
    }

    if let Some(mvex) = find_box(moov, 8, moov.len(), "mvex")
        && let Some(trex) = find_box(moov, mvex.body, mvex.end, "trex")
    {
        t.trex_duration = u32_at(moov, trex.body + 12);
        t.trex_size = u32_at(moov, trex.body + 16);
        t.trex_flags = i32_at(moov, trex.body + 20);
    }
    Some(())
}

fn read_moof(t: &mut TrackData, moof: &[u8], moof_start: i64) {
    let trafs: Vec<BoxRef> = collect_boxes(moof, 8, moof.len())
        .into_iter()
        .filter(|b| b.typ == "traf")
        .collect();
    for traf in trafs {
        let mut base_data_offset: i64 = -1;
        let mut default_duration = t.trex_duration;
        let mut default_size = t.trex_size;
        let mut default_flags = t.trex_flags;
        for child in collect_boxes(moof, traf.body, traf.end) {
            if child.typ == "tfhd" {
                let b = child.body;
                let flags =
                    ((moof[b + 1] as u32) << 16) | ((moof[b + 2] as u32) << 8) | moof[b + 3] as u32;
                let mut i = b + 8;
                if (flags & 0x01) != 0 {
                    base_data_offset = i64_at(moof, i);
                    i += 8;
                }
                if (flags & 0x02) != 0 {
                    i += 4;
                }
                if (flags & 0x08) != 0 {
                    default_duration = u32_at(moof, i);
                    i += 4;
                }
                // ★ ISO 14496-12 §8.8.7 字段顺序：duration → size(0x10) → flags(0x20)。
                //   顺序写反时，当 moof 只带 default-sample-flags(0x20)，flags 值
                //   （如关键帧标志 0x02000000）会被当成每样本 33MB 的 size →
                //   样本偏移一路累计飞出文件尾（「样本读取越界」）。
                if (flags & 0x10) != 0 {
                    default_size = u32_at(moof, i);
                    i += 4;
                }
                if (flags & 0x20) != 0 {
                    default_flags = i32_at(moof, i);
                }
            }
            // tfdt：片段的 decode time 已在各样本时长里连续累计，无需另记
        }
        let base = if base_data_offset >= 0 { base_data_offset } else { moof_start };
        for child in collect_boxes(moof, traf.body, traf.end) {
            if child.typ == "trun" {
                read_trun(t, moof, &child, base, default_duration, default_size, default_flags);
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn read_trun(
    t: &mut TrackData,
    moof: &[u8],
    box_ref: &BoxRef,
    base: i64,
    default_duration: i64,
    default_size: i64,
    default_flags: i32,
) {
    let b = box_ref.body;
    let version = moof[b] as u32;
    let flags = ((moof[b + 1] as u32) << 16) | ((moof[b + 2] as u32) << 8) | moof[b + 3] as u32;
    let count = i32_at(moof, b + 4);
    let mut i = b + 8;
    let mut data_offset: i64 = 0;
    if (flags & 0x01) != 0 {
        data_offset = i32_at(moof, i) as i64;
        i += 4;
    }
    let first_flags_set = (flags & 0x04) != 0;
    let mut first_flags: i32 = i32::MIN;
    if first_flags_set {
        first_flags = i32_at(moof, i);
        i += 4;
    }
    let mut sample_offset = base + data_offset;
    for s in 0..count.max(0) {
        let mut duration = default_duration;
        let mut size = default_size;
        let mut sample_flags =
            if s == 0 && first_flags != i32::MIN { first_flags } else { default_flags };
        let mut cts: i64 = 0;
        if (flags & 0x100) != 0 {
            duration = u32_at(moof, i);
            i += 4;
        }
        if (flags & 0x200) != 0 {
            size = u32_at(moof, i);
            i += 4;
        }
        if (flags & 0x400) != 0 {
            sample_flags = i32_at(moof, i);
            i += 4;
        }
        if (flags & 0x800) != 0 {
            cts = if version == 0 { u32_at(moof, i) } else { i32_at(moof, i) as i64 };
            i += 4;
        }
        t.offsets.push(sample_offset);
        t.sizes.push(size);
        t.durations.push(duration);
        // sample_depends_on == 2 表示 I 帧；缺省(0)时把每个 trun 的首样本当关键帧
        let depends_on = (sample_flags >> 24) & 0x3;
        if depends_on == 2 || (depends_on == 0 && first_flags != i32::MIN && s == 0) {
            let idx = t.durations.len() as i64;
            t.sync.push(idx);
        }
        match t.cts_runs.last_mut() {
            Some(last) if last.1 == cts => last.0 += 1,
            _ => t.cts_runs.push((1, cts)),
        }
        sample_offset += size;
    }
}

/// moov 里一个 box 的边界（start 含头，body 是头之后）。
struct BoxRef {
    typ: String,
    #[allow(dead_code)]
    start: usize,
    body: usize,
    end: usize,
}

fn collect_boxes(bytes: &[u8], start: usize, end: usize) -> Vec<BoxRef> {
    let mut out = Vec::new();
    let mut pos = start;
    while pos + 8 <= end {
        let mut size = i32_at(bytes, pos) as usize;
        let typ = String::from_utf8_lossy(&bytes[pos + 4..pos + 8]).to_string();
        let mut header_len = 8usize;
        if size == 1 {
            if pos + 16 > end {
                break;
            }
            size = u64_at(bytes, pos + 8) as usize;
            header_len = 16;
        } else if size == 0 {
            size = end - pos;
        }
        if size == 0 || pos + size > end {
            break;
        }
        out.push(BoxRef { typ, start: pos, body: pos + header_len, end: pos + size });
        pos += size;
    }
    out
}

fn find_box(bytes: &[u8], start: usize, end: usize, typ: &str) -> Option<BoxRef> {
    collect_boxes(bytes, start, end).into_iter().find(|b| b.typ == typ)
}

fn language_of(bytes: &[u8], offset: usize) -> String {
    let packed = ((bytes[offset] as u16) << 8) | bytes[offset + 1] as u16;
    let c1 = (((packed >> 10) & 0x1F) + 0x60) as u8 as char;
    let c2 = (((packed >> 5) & 0x1F) + 0x60) as u8 as char;
    let c3 = ((packed & 0x1F) + 0x60) as u8 as char;
    format!("{c1}{c2}{c3}")
}

// ---------------------------------------------------------------------------
// 写标准 MP4
// ---------------------------------------------------------------------------

/// 分块写入：每块约 1 秒，两轨按时间交错，兼顾顺序读与拖动。
#[derive(Clone)]
struct Chunk {
    track: usize,
    start_sample: usize,
    count: usize,
    bytes: i64,
    seconds: f64,
    offset: i64,
}

fn write_tracks(tracks: &mut [&mut TrackData], out: &mut dyn Write) -> std::io::Result<()> {
    let mut chunks: Vec<Chunk> = Vec::new();
    for (ti, t) in tracks.iter().enumerate() {
        let total = t.durations.len();
        if total == 0 {
            continue;
        }
        let avg = (t.total_duration() / total.max(1) as i64).max(1);
        let per = (t.timescale / avg).max(1) as usize;
        let mut start = 0usize;
        let mut dts: i64 = 0;
        while start < total {
            let count = per.min(total - start);
            let mut bytes: i64 = 0;
            for k in start..start + count {
                bytes += t.sizes[k];
            }
            chunks.push(Chunk {
                track: ti,
                start_sample: start,
                count,
                bytes,
                seconds: dts as f64 / t.timescale as f64,
                offset: 0,
            });
            for k in start..start + count {
                dts += t.durations[k];
            }
            start += count;
        }
    }
    chunks.sort_by(|a, b| {
        a.seconds
            .partial_cmp(&b.seconds)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.track.cmp(&b.track))
    });

    let ftyp = build_ftyp();
    // mdat 头长度先按 payload 定：>4GB 走 64 位 box（16B 头），否则 32 位（8B 头）。
    // 若仍按固定 +8 计算起始偏移，>4GB 产物的 co64 全部差 8 字节、无法播放。
    let payload: i64 = chunks.iter().map(|c| c.bytes).sum();
    let mdat_header_len: i64 = if 8 + payload > u32::MAX as i64 { 16 } else { 8 };
    let mut moov = build_moov(tracks, &chunks);
    let mut mdat_start = ftyp.len() as i64 + moov.len() as i64 + mdat_header_len;
    assign_offsets(&mut chunks, mdat_start);
    moov = build_moov(tracks, &chunks);
    let expected = ftyp.len() as i64 + moov.len() as i64 + mdat_header_len;
    if expected != mdat_start {
        mdat_start = expected;
        assign_offsets(&mut chunks, mdat_start);
        moov = build_moov(tracks, &chunks);
    }

    out.write_all(&ftyp)?;
    out.write_all(&moov)?;
    if 8 + payload > u32::MAX as i64 {
        out.write_all(&u32_bytes(1))?;
        out.write_all(b"mdat")?;
        out.write_all(&u64_bytes((16 + payload) as u64))?;
    } else {
        out.write_all(&u32_bytes((8 + payload) as u32))?;
        out.write_all(b"mdat")?;
    }
    let mut buffer = vec![0u8; 1 << 20];
    for chunk in &chunks {
        let t = &mut *tracks[chunk.track];
        for i in chunk.start_sample..chunk.start_sample + chunk.count {
            copy_sample(t, t.offsets[i], t.sizes[i], out, &mut buffer)?;
        }
    }
    Ok(())
}

fn assign_offsets(chunks: &mut [Chunk], mdat_start: i64) {
    let mut pos = mdat_start;
    for chunk in chunks.iter_mut() {
        chunk.offset = pos;
        pos += chunk.bytes;
    }
}

/// 逐样本从源文件搬运；读不满（越界/源被截断）直接报错 —— 拒绝产出损坏文件。
fn copy_sample(
    track: &mut TrackData,
    offset: i64,
    size: i64,
    out: &mut dyn Write,
    buffer: &mut [u8],
) -> std::io::Result<()> {
    if offset < 0 || size < 0 {
        return Err(std::io::Error::other(format!("样本区间非法 offset={offset} size={size}")));
    }
    let mut pos = offset as u64;
    let mut remain = size as u64;
    while remain > 0 {
        let want = (buffer.len() as u64).min(remain) as usize;
        match read_at(track.source.as_mut(), pos, &mut buffer[..want]) {
            Some(()) => {
                out.write_all(&buffer[..want])?;
                pos += want as u64;
                remain -= want as u64;
            }
            None => {
                return Err(std::io::Error::other(format!("样本读取越界 offset={pos}")));
            }
        }
    }
    Ok(())
}

fn build_moov(tracks: &mut [&mut TrackData], chunks: &[Chunk]) -> Vec<u8> {
    let durations_ms: Vec<i64> = tracks
        .iter()
        .map(|t| t.total_duration() * MOVIE_TIMESCALE / t.timescale.max(1))
        .collect();
    let movie_duration = durations_ms.iter().copied().max().unwrap_or(0);

    let mut moov = Vec::new();
    let mut mvhd = Vec::new();
    full_box_header(&mut mvhd, 0, 0);
    mvhd.extend(u32_bytes(0));
    mvhd.extend(u32_bytes(0));
    mvhd.extend(u32_bytes(MOVIE_TIMESCALE as u32));
    mvhd.extend(u32_bytes(movie_duration as u32));
    mvhd.extend(u32_bytes(0x00010000)); // rate 1.0
    mvhd.extend(u16_bytes(0x0100)); // volume 1.0
    mvhd.extend(u16_bytes(0));
    mvhd.extend(u32_bytes(0));
    mvhd.extend(u32_bytes(0));
    mvhd.extend(IDENTITY_MATRIX);
    mvhd.extend([0u8; 24]);
    mvhd.extend(u32_bytes(tracks.len() as u32 + 1)); // next_track_ID
    moov.extend(box_bytes("mvhd", &mvhd));

    for (ti, t) in tracks.iter().enumerate() {
        let track_duration_ms = durations_ms[ti];
        let mut trak = Vec::new();

        let mut tkhd = Vec::new();
        full_box_header(&mut tkhd, 0, 3); // track enabled | in movie
        tkhd.extend(u32_bytes(0));
        tkhd.extend(u32_bytes(0));
        tkhd.extend(u32_bytes(ti as u32 + 1));
        tkhd.extend(u32_bytes(0));
        tkhd.extend(u32_bytes(track_duration_ms as u32));
        tkhd.extend([0u8; 8]);
        tkhd.extend(u16_bytes(0)); // layer
        tkhd.extend(u16_bytes(0)); // alternate_group
        tkhd.extend(u16_bytes(if t.handler == HANDLER_AUDIO { 0x0100 } else { 0 }));
        tkhd.extend(u16_bytes(0));
        tkhd.extend(t.matrix.as_deref().unwrap_or(&IDENTITY_MATRIX));
        tkhd.extend(u32_bytes((t.width * 65536.0).round() as i32 as u32));
        tkhd.extend(u32_bytes((t.height * 65536.0).round() as i32 as u32));
        trak.extend(box_bytes("tkhd", &tkhd));

        if !t.edits.is_empty() {
            let mut elst = Vec::new();
            full_box_header(&mut elst, 0, 0);
            elst.extend(u32_bytes(t.edits.len() as u32));
            for edit in &t.edits {
                let mut segment = edit.0;
                if t.source_movie_timescale != MOVIE_TIMESCALE && t.source_movie_timescale > 0 {
                    segment = segment * MOVIE_TIMESCALE / t.source_movie_timescale;
                }
                // 源里「最后一段」的段时长常写 0（意为到媒体末尾），补成实际剩余时长
                if segment == 0 {
                    let remaining = t.total_duration() - edit.1;
                    segment = (remaining * MOVIE_TIMESCALE / t.timescale.max(1)).max(0);
                }
                elst.extend(u32_bytes(segment as u32));
                elst.extend(u32_bytes(edit.1 as u32));
                elst.extend(u32_bytes(edit.2 as u32));
            }
            trak.extend(box_bytes("edts", &box_bytes("elst", &elst)));
        }

        let mut mdia = Vec::new();
        let mut mdhd = Vec::new();
        full_box_header(&mut mdhd, 0, 0);
        mdhd.extend(u32_bytes(0));
        mdhd.extend(u32_bytes(0));
        mdhd.extend(u32_bytes(t.timescale as u32));
        mdhd.extend(u32_bytes(t.total_duration() as u32));
        mdhd.extend(u16_bytes(pack_language(&t.language)));
        mdhd.extend(u16_bytes(0));
        mdia.extend(box_bytes("mdhd", &mdhd));

        let mut hdlr = Vec::new();
        full_box_header(&mut hdlr, 0, 0);
        hdlr.extend(u32_bytes(0));
        hdlr.extend(t.handler.as_bytes());
        hdlr.extend([0u8; 12]);
        hdlr.extend(
            if t.handler == HANDLER_AUDIO { "SoundHandler" } else { "VideoHandler" }.as_bytes(),
        );
        hdlr.push(0);
        mdia.extend(box_bytes("hdlr", &hdlr));

        let mut minf = Vec::new();
        let mut media_header = Vec::new();
        if t.handler == HANDLER_AUDIO {
            full_box_header(&mut media_header, 0, 0);
            media_header.extend(u16_bytes(0));
            media_header.extend(u16_bytes(0));
            minf.extend(box_bytes("smhd", &media_header));
        } else {
            full_box_header(&mut media_header, 0, 1);
            media_header.extend([0u8; 8]);
            minf.extend(box_bytes("vmhd", &media_header));
        }
        let mut dref = Vec::new();
        full_box_header(&mut dref, 0, 0);
        dref.extend(u32_bytes(1));
        let mut url = Vec::new();
        full_box_header(&mut url, 0, 1); // 媒体数据就在本文件里
        dref.extend(box_bytes("url ", &url));
        minf.extend(box_bytes("dinf", &box_bytes("dref", &dref)));

        // ---- stbl ----
        let mut stbl = Vec::new();
        stbl.extend(&t.stsd); // 原始 stsd：含 avcC / hvcC / esds，原样搬运

        let mut stts_runs: Vec<(i64, i64)> = Vec::new();
        for &d in &t.durations {
            match stts_runs.last_mut() {
                Some(last) if last.1 == d => last.0 += 1,
                _ => stts_runs.push((1, d)),
            }
        }
        let mut stts = Vec::new();
        full_box_header(&mut stts, 0, 0);
        stts.extend(u32_bytes(stts_runs.len() as u32));
        for run in &stts_runs {
            stts.extend(u32_bytes(run.0 as u32));
            stts.extend(u32_bytes(run.1 as u32));
        }
        stbl.extend(box_bytes("stts", &stts));

        if t.cts_runs.iter().any(|r| r.1 != 0) {
            let negative = t.cts_runs.iter().any(|r| r.1 < 0);
            let mut ctts = Vec::new();
            full_box_header(&mut ctts, 0, if negative { 1 } else { 0 });
            ctts.extend(u32_bytes(t.cts_runs.len() as u32));
            for run in &t.cts_runs {
                ctts.extend(u32_bytes(run.0 as u32));
                ctts.extend(u32_bytes(run.1 as u32));
            }
            stbl.extend(box_bytes("ctts", &ctts));
        }

        if t.handler == HANDLER_VIDEO && !t.sync.is_empty() && t.sync.len() != t.durations.len() {
            let mut stss = Vec::new();
            full_box_header(&mut stss, 0, 0);
            stss.extend(u32_bytes(t.sync.len() as u32));
            for &s in &t.sync {
                stss.extend(u32_bytes(s as u32));
            }
            stbl.extend(box_bytes("stss", &stss));
        }

        let mut stsz = Vec::new();
        full_box_header(&mut stsz, 0, 0);
        stsz.extend(u32_bytes(0));
        stsz.extend(u32_bytes(t.sizes.len() as u32));
        for &s in &t.sizes {
            stsz.extend(u32_bytes(s as u32));
        }
        stbl.extend(box_bytes("stsz", &stsz));

        let mine: Vec<&Chunk> = chunks.iter().filter(|c| c.track == ti).collect();
        let mut stsc_runs: Vec<(i64, i64, i64)> = Vec::new();
        for (index, chunk) in mine.iter().enumerate() {
            match stsc_runs.last_mut() {
                Some(last) if last.1 == chunk.count as i64 => {}
                _ => stsc_runs.push((index as i64 + 1, chunk.count as i64, 1)),
            }
        }
        let mut stsc = Vec::new();
        full_box_header(&mut stsc, 0, 0);
        stsc.extend(u32_bytes(stsc_runs.len() as u32));
        for run in &stsc_runs {
            stsc.extend(u32_bytes(run.0 as u32));
            stsc.extend(u32_bytes(run.1 as u32));
            stsc.extend(u32_bytes(run.2 as u32));
        }
        stbl.extend(box_bytes("stsc", &stsc));

        let co64 = mine.iter().any(|c| c.offset > u32::MAX as i64);
        let mut stco = Vec::new();
        full_box_header(&mut stco, 0, 0);
        stco.extend(u32_bytes(mine.len() as u32));
        for chunk in &mine {
            if co64 {
                stco.extend(u64_bytes(chunk.offset as u64));
            } else {
                stco.extend(u32_bytes(chunk.offset as u32));
            }
        }
        stbl.extend(box_bytes(if co64 { "co64" } else { "stco" }, &stco));

        minf.extend(box_bytes("stbl", &stbl));
        mdia.extend(box_bytes("minf", &minf));
        trak.extend(box_bytes("mdia", &mdia));
        moov.extend(box_bytes("trak", &trak));
    }
    box_bytes("moov", &moov)
}

fn build_ftyp() -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend(b"isom");
    payload.extend(u32_bytes(512));
    payload.extend(b"isomiso2avc1mp41");
    box_bytes("ftyp", &payload)
}

// ---------------------------------------------------------------------------
// 字节工具
// ---------------------------------------------------------------------------

const IDENTITY_MATRIX: [u8; 36] = [
    0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, 0, 0, 0, 0, // a = 1.0
    0, 0, 0, 0, 0x00, 0x01, 0x00, 0x00, 0, 0, 0, 0, // b = 1.0
    0, 0, 0, 0, 0, 0, 0, 0, 0x40, 0x00, 0x00, 0x00, // d = 16384
];

fn box_bytes(typ: &str, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(8 + payload.len());
    out.extend(u32_bytes(8 + payload.len() as u32));
    out.extend(typ.as_bytes());
    out.extend_from_slice(payload);
    out
}

/// FullBox 的 version + flags（4 字节）；外层由 [box_bytes] 补 size/type。
fn full_box_header(out: &mut Vec<u8>, version: u32, flags: u32) {
    out.push(version as u8);
    out.push(((flags >> 16) & 0xFF) as u8);
    out.push(((flags >> 8) & 0xFF) as u8);
    out.push((flags & 0xFF) as u8);
}

fn u16_bytes(value: u16) -> [u8; 2] {
    [(value >> 8) as u8, value as u8]
}

fn u32_bytes(value: u32) -> [u8; 4] {
    [
        (value >> 24) as u8,
        (value >> 16) as u8,
        (value >> 8) as u8,
        value as u8,
    ]
}

fn u64_bytes(value: u64) -> [u8; 8] {
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&u32_bytes((value >> 32) as u32));
    out[4..].copy_from_slice(&u32_bytes(value as u32));
    out
}

fn pack_language(language: &str) -> u16 {
    let mut chars = language.chars();
    let (Some(c1), Some(c2), Some(c3)) = (chars.next(), chars.next(), chars.next()) else {
        return 0x55C4; // und
    };
    let c1 = (c1 as i32 - 0x60) & 0x1F;
    let c2 = (c2 as i32 - 0x60) & 0x1F;
    let c3 = (c3 as i32 - 0x60) & 0x1F;
    ((c1 << 10) | (c2 << 5) | c3) as u16
}

fn u32_at(bytes: &[u8], offset: usize) -> i64 {
    let b = &bytes[offset..offset + 4];
    u32::from_be_bytes([b[0], b[1], b[2], b[3]]) as i64
}

fn u64_at(bytes: &[u8], offset: usize) -> u64 {
    let b = &bytes[offset..offset + 8];
    u64::from_be_bytes(b.try_into().unwrap())
}

fn i32_at(bytes: &[u8], offset: usize) -> i32 {
    let v = u32_at(bytes, offset) as u32;
    v as i32
}

fn i64_at(bytes: &[u8], offset: usize) -> i64 {
    u64_at(bytes, offset) as i64
}

// ---------------------------------------------------------------------------
// 测试（DashMergedFileNameTest + 构造极小 fMP4 的合轨 roundtrip）
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// DashMergedFileNameTest.mergedFileNameEndsWithMp4
    #[test]
    fn merged_file_name_ends_with_mp4() {
        let name = dash_merged_file_name(42);
        assert!(name.ends_with(".mp4"), "合轨输出文件名必须以 .mp4 结尾");
        assert_eq!(name, "dash_merged_42.mp4");
    }

    /// DashMergedFileNameTest.mergedFileNamePreservesTaskId
    #[test]
    fn merged_file_name_preserves_task_id() {
        assert_eq!(dash_merged_file_name(7), "dash_merged_7.mp4");
        assert_eq!(dash_merged_file_name(123456), "dash_merged_123456.mp4");
    }

    // ---- 极小 fMP4 构造工具 ----

    fn mvhd_box(timescale: u32, duration: u32) -> Vec<u8> {
        let mut p = Vec::new();
        full_box_header(&mut p, 0, 0);
        p.extend(u32_bytes(0)); // creation
        p.extend(u32_bytes(0)); // modification
        p.extend(u32_bytes(timescale));
        p.extend(u32_bytes(duration));
        p.extend(u32_bytes(0x00010000));
        p.extend(u16_bytes(0x0100));
        p.extend(u16_bytes(0));
        p.extend(u32_bytes(0));
        p.extend(u32_bytes(0));
        p.extend(IDENTITY_MATRIX);
        p.extend([0u8; 24]);
        p.extend(u32_bytes(2));
        box_bytes("mvhd", &p)
    }

    fn trak_box(track_id: u32, handler: &str, timescale: u32, duration: u32) -> Vec<u8> {
        let mut tkhd = Vec::new();
        full_box_header(&mut tkhd, 0, 3);
        tkhd.extend(u32_bytes(0));
        tkhd.extend(u32_bytes(0));
        tkhd.extend(u32_bytes(track_id));
        tkhd.extend(u32_bytes(0));
        tkhd.extend(u32_bytes(duration));
        tkhd.extend([0u8; 8]);
        tkhd.extend(u16_bytes(0));
        tkhd.extend(u16_bytes(0));
        tkhd.extend(u16_bytes(0));
        tkhd.extend(u16_bytes(0));
        tkhd.extend(IDENTITY_MATRIX);
        // 宽高 16.16（视频 64x32；音频按 0）
        if handler == "vide" {
            tkhd.extend(u32_bytes(64 << 16));
            tkhd.extend(u32_bytes(32 << 16));
        } else {
            tkhd.extend(u32_bytes(0));
            tkhd.extend(u32_bytes(0));
        }
        let mut mdhd = Vec::new();
        full_box_header(&mut mdhd, 0, 0);
        mdhd.extend(u32_bytes(0));
        mdhd.extend(u32_bytes(0));
        mdhd.extend(u32_bytes(timescale));
        mdhd.extend(u32_bytes(duration));
        mdhd.extend(u16_bytes(0x55C4)); // und
        mdhd.extend(u16_bytes(0));
        let mut hdlr = Vec::new();
        full_box_header(&mut hdlr, 0, 0);
        hdlr.extend(u32_bytes(0));
        hdlr.extend(handler.as_bytes());
        hdlr.extend([0u8; 12]);
        hdlr.extend(b"Handler");
        hdlr.push(0);
        // stsd：一条最简 avc1 / mp4a（载荷内容对解析器不敏感，只搬运）
        let mut entry = Vec::new();
        if handler == "vide" {
            entry.extend(u32_bytes(0)); // reserved
            entry.extend(u16_bytes(0));
            entry.extend(u16_bytes(1)); // data_reference_index
            entry.extend(u16_bytes(0));
            entry.extend(u16_bytes(0));
            entry.extend(u16_bytes(0));
            entry.extend(u16_bytes(0));
            entry.extend(u16_bytes(32)); // width
            entry.extend(u16_bytes(64)); // height
            entry.extend(u32_bytes(0x00480000)); // horiz dpi
            entry.extend(u32_bytes(0x00480000));
            entry.extend(u32_bytes(0));
            entry.extend(u16_bytes(1));
            entry.extend(u16_bytes(0x18));
            entry.extend([0xFFu8; 32]);
            entry.extend(u32_bytes(0));
            entry = box_bytes("avc1", &entry);
        } else {
            entry.extend(u32_bytes(0));
            entry.extend(u16_bytes(0));
            entry.extend(u16_bytes(1));
            entry.extend(u32_bytes(0));
            entry.extend(u32_bytes(0));
            entry.extend(u16_bytes(2)); // channels
            entry.extend(u16_bytes(16)); // sample size
            entry.extend(u16_bytes(0));
            entry.extend(u16_bytes(0));
            entry.extend(u32_bytes(44100 << 16));
            entry = box_bytes("mp4a", &entry);
        }
        let mut stsd = Vec::new();
        full_box_header(&mut stsd, 0, 0);
        stsd.extend(u32_bytes(1));
        stsd.extend(&entry);
        let stbl = box_bytes("stbl", &box_bytes("stsd", &stsd));
        let mut minf_payload = Vec::new();
        if handler == "vide" {
            let mut vmhd = Vec::new();
            full_box_header(&mut vmhd, 0, 1);
            vmhd.extend([0u8; 8]);
            minf_payload.extend(box_bytes("vmhd", &vmhd));
        } else {
            let mut smhd = Vec::new();
            full_box_header(&mut smhd, 0, 0);
            smhd.extend(u16_bytes(0));
            smhd.extend(u16_bytes(0));
            minf_payload.extend(box_bytes("smhd", &smhd));
        }
        minf_payload.extend(stbl);
        let minf = box_bytes("minf", &minf_payload);
        let mdia = box_bytes(
            "mdia",
            &[box_bytes("mdhd", &mdhd), box_bytes("hdlr", &hdlr), minf].concat(),
        );
        box_bytes("trak", &[box_bytes("tkhd", &tkhd), mdia].concat())
    }

    fn trex_box(track_id: u32, default_duration: u32, default_size: u32, default_flags: u32) -> Vec<u8> {
        let mut p = Vec::new();
        full_box_header(&mut p, 0, 0);
        p.extend(u32_bytes(track_id));
        p.extend(u32_bytes(1)); // default_sample_description_index
        p.extend(u32_bytes(default_duration));
        p.extend(u32_bytes(default_size));
        p.extend(u32_bytes(default_flags));
        box_bytes("trex", &p)
    }

    /// 一个 moof：traf{tfhd, trun} + 对应 mdat 数据（紧跟在 moof 之后）。
    /// - `tfhd_flags`：0x10 时写 default_sample_size，0x20 时写 default_sample_flags（0x10 先写）；
    /// - `trun_flags`：0x100|0x200 = 逐样本 duration+size；data_offset(0x01) 自动按
    ///   「moof 长度 + mdat 头 8」计算（trun 的 data_offset 相对 moof 起点无符号 32 位）。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn moof_mdat(
        sequence: u32,
        sample_count: usize,
        sample_size: u32,
        tfhd_flags: u32,
        tfhd_default_size: u32,
        tfhd_default_flags: u32,
        trun_flags: u32,
        duration: u32,
        data: &[u8],
    ) -> Vec<u8> {
        let build = |data_offset: u32| -> Vec<u8> {
            let mut tfhd = Vec::new();
            full_box_header(&mut tfhd, 0, tfhd_flags);
            tfhd.extend(u32_bytes(1)); // track_id
            if (tfhd_flags & 0x10) != 0 {
                tfhd.extend(u32_bytes(tfhd_default_size));
            }
            if (tfhd_flags & 0x20) != 0 {
                tfhd.extend(u32_bytes(tfhd_default_flags));
            }
            let mut trun = Vec::new();
            let flags = trun_flags | 0x01; // 始终带 data_offset
            full_box_header(&mut trun, 0, flags);
            trun.extend(u32_bytes(sample_count as u32));
            trun.extend(u32_bytes(data_offset));
            for _ in 0..sample_count {
                if (flags & 0x100) != 0 {
                    trun.extend(u32_bytes(duration));
                }
                if (flags & 0x200) != 0 {
                    trun.extend(u32_bytes(sample_size));
                }
            }
            let traf =
                box_bytes("traf", &[box_bytes("tfhd", &tfhd), box_bytes("trun", &trun)].concat());
            let mut mfhd = Vec::new();
            full_box_header(&mut mfhd, 0, 0);
            mfhd.extend(u32_bytes(sequence));
            box_bytes("moof", &[box_bytes("mfhd", &mfhd), traf].concat())
        };
        // 两遍构建：第一遍拿 moof 长度，第二遍回填正确的 data_offset（长度不变）
        let probe = build(0);
        let mdat = box_bytes("mdat", data);
        let moof = build(probe.len() as u32 + 8);
        assert_eq!(moof.len(), probe.len());
        [moof, mdat].concat()
    }

    /// 构造一路可被 DashMuxer 解析的分片 MP4（1 moov + N moof/mdat）。
    /// pub(crate)：download 引擎的 DASH 端到端回环测试也要用同一夹具。
    pub(crate) fn build_fragmented(handler: &str, frags: &[Vec<u8>]) -> Vec<u8> {
        let track_id = if handler == "vide" { 1 } else { 2 };
        let mut moov = Vec::new();
        moov.extend(mvhd_box(1000, 1000));
        moov.extend(trak_box(track_id, handler, 1000, 1000));
        let mvex = box_bytes("mvex", &[trex_box(track_id, 100, 0, 0)].concat());
        moov.extend(mvex);
        let mut out = box_bytes("ftyp", &[b"isom".to_vec(), u32_bytes(512u32).to_vec(), b"isomiso2avc1mp41".to_vec()].concat());
        out.extend(box_bytes("moov", &moov));
        for frag in frags {
            out.extend_from_slice(frag);
        }
        out
    }

    fn find_top_box(bytes: &[u8], typ: &str) -> Option<(usize, usize)> {
        let mut pos = 0usize;
        while pos + 8 <= bytes.len() {
            let size = u32_at(bytes, pos) as usize;
            let t = String::from_utf8_lossy(&bytes[pos + 4..pos + 8]).to_string();
            if t == typ {
                return Some((pos, size));
            }
            if size == 0 {
                break;
            }
            pos += size;
        }
        None
    }

    /// 基础 roundtrip：两轨各 1 个 moof（trun 逐样本 duration+size，tfhd 只带 0x20 flags）。
    /// ★ 这是「千字文」回归形态：moof 只带 default-sample-flags（0x02000000），
    ///   tfhd 顺序解析错误时该值会被当成每样本 33MB 的 size → 样本读取越界。
    #[test]
    fn mux_roundtrip_with_flags_only_tfhd() {
        let video_data: Vec<u8> = (0..40u8).collect();
        let audio_data: Vec<u8> = (100..124u8).collect();
        let video_frag = moof_mdat(1, 4, 10, 0x20, 0, 0x02000000, 0x100 | 0x200, 100, &video_data);
        let audio_frag = moof_mdat(1, 3, 8, 0x20, 0, 0x02000000, 0x100 | 0x200, 100, &audio_data);
        let video = build_fragmented("vide", &[video_frag]);
        let audio = build_fragmented("soun", &[audio_frag]);
        assert!(video.len() > 40 && audio.len() > 24);

        let out = mux(&video, &audio).expect("合轨应成功");
        // 顶层结构：ftyp + moov + mdat
        assert_eq!(&out[4..8], b"ftyp");
        let (_, moov_size) = find_top_box(&out, "moov").expect("应有 moov");
        let (moov_pos, _) = find_top_box(&out, "moov").unwrap();
        let (mdat_pos, mdat_size) = find_top_box(&out, "mdat").expect("应有 mdat");
        assert_eq!(mdat_pos, moov_pos + moov_size);
        // mdat 载荷 = 视频样本 + 音频样本（同秒内按轨道序：视频在前）
        let payload = &out[mdat_pos + 8..mdat_pos + mdat_size];
        let mut expected = Vec::new();
        expected.extend_from_slice(&video_data);
        expected.extend_from_slice(&audio_data);
        assert_eq!(payload, &expected[..], "mdat 应为两轨样本按块序拼接");
        // 总大小 = ftyp + moov + 8 + 样本总量
        assert_eq!(out.len(), mdat_pos + 8 + 64);
    }

    /// tfhd 带默认样本大小（0x10）：无逐样本 size 的 trun 用 default_sample_size。
    /// 字段顺序修复后，0x10 的值必须先于 0x20 读出（本用例同时带 0x10|0x20）。
    #[test]
    fn tfhd_default_size_parsed_before_flags() {
        let video_data: Vec<u8> = vec![0xAB; 4 * 6];
        let audio_data: Vec<u8> = vec![0xCD; 3 * 5];
        // tfhd flags = 0x10|0x20：先写 default_sample_size=6，再写 default_sample_flags=0x02000000
        let video_frag = moof_mdat(1, 4, 0, 0x10 | 0x20, 6, 0x02000000, 0x100, 100, &video_data);
        let audio_frag = moof_mdat(1, 3, 0, 0x10 | 0x20, 5, 0x02000000, 0x100, 100, &audio_data);
        let video = build_fragmented("vide", &[video_frag]);
        let audio = build_fragmented("soun", &[audio_frag]);
        let out = mux(&video, &audio).expect("合轨应成功");
        let (mdat_pos, mdat_size) = find_top_box(&out, "mdat").unwrap();
        assert_eq!(mdat_size - 8, video_data.len() + audio_data.len());
        assert_eq!(&out[mdat_pos + 8..mdat_pos + 8 + video_data.len()], &video_data[..]);
    }

    /// 样本读取越界守卫：trun 声明的样本量超出 mdat 实际字节时必须报错而不是产出损坏文件。
    #[test]
    fn out_of_range_samples_rejected() {
        let video_data: Vec<u8> = vec![0u8; 8]; // 只有 8 字节
        let video_frag = moof_mdat(1, 4, 10, 0x20, 0, 0x02000000, 0x100 | 0x200, 100, &video_data);
        let audio_data: Vec<u8> = vec![1u8; 24];
        let audio_frag = moof_mdat(1, 3, 8, 0x20, 0, 0x02000000, 0x100 | 0x200, 100, &audio_data);
        let video = build_fragmented("vide", &[video_frag]);
        let audio = build_fragmented("soun", &[audio_frag]);
        let result = mux(&video, &audio);
        assert!(result.is_err(), "声明样本 4x10=40 字节但 mdat 只有 8 字节，必须拒绝");
    }

    /// 多 moof：样本偏移跨片段累计（trun data_offset 相对 moof 起点自动计算）。
    #[test]
    fn multiple_fragments_offsets() {
        let d1: Vec<u8> = (0..20u8).collect();
        let d2: Vec<u8> = (50..70u8).collect();
        let a1: Vec<u8> = (200..216u8).collect();
        let video_frag1 = moof_mdat(1, 2, 10, 0x20, 0, 0x02000000, 0x100 | 0x200, 100, &d1);
        let video_frag2 = moof_mdat(2, 2, 10, 0x20, 0, 0x02000000, 0x100 | 0x200, 100, &d2);
        let audio_frag = moof_mdat(1, 2, 8, 0x20, 0, 0x02000000, 0x100 | 0x200, 100, &a1);
        let video = build_fragmented("vide", &[video_frag1, video_frag2]);
        let audio = build_fragmented("soun", &[audio_frag]);
        let out = mux(&video, &audio).expect("合轨应成功");
        let (mdat_pos, mdat_size) = find_top_box(&out, "mdat").unwrap();
        assert_eq!(mdat_size - 8, d1.len() + d2.len() + a1.len());
        assert_eq!(&out[mdat_pos + 8..mdat_pos + 8 + 20], &d1[..]);
        assert_eq!(&out[mdat_pos + 28..mdat_pos + 48], &d2[..]);
    }

    /// mux_to_path 文件版与内存版一致。
    #[test]
    fn mux_to_path_matches() {
        let dir = tempfile::tempdir().unwrap();
        let video_data: Vec<u8> = (0..40u8).collect();
        let audio_data: Vec<u8> = (100..124u8).collect();
        let video_frag = moof_mdat(1, 4, 10, 0x20, 0, 0x02000000, 0x100 | 0x200, 100, &video_data);
        let audio_frag = moof_mdat(1, 3, 8, 0x20, 0, 0x02000000, 0x100 | 0x200, 100, &audio_data);
        let video = build_fragmented("vide", &[video_frag]);
        let audio = build_fragmented("soun", &[audio_frag]);
        let vp = dir.path().join("v.m4s");
        let ap = dir.path().join("a.m4s");
        let op = dir.path().join("out.mp4");
        std::fs::write(&vp, &video).unwrap();
        std::fs::write(&ap, &audio).unwrap();
        mux_to_path(&vp, &ap, &op).expect("文件版合轨应成功");
        let from_file = std::fs::read(&op).unwrap();
        assert_eq!(from_file, mux(&video, &audio).unwrap());
    }

    /// 非分片输入（只有 moov 没有 moof）必须被拒绝（交由 ffmpeg / 原文件兜底）。
    #[test]
    fn non_fragmented_rejected() {
        let mut video = box_bytes("ftyp", &[b"isom".to_vec(), u32_bytes(512u32).to_vec()].concat());
        video.extend(box_bytes(
            "moov",
            &[mvhd_box(1000, 1000), trak_box(1, "vide", 1000, 1000)].concat(),
        ));
        let audio = video.clone();
        assert!(mux(&video, &audio).is_err());
    }
}
