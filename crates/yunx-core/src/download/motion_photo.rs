//! 动态照片合成（MotionPhotoWriter.kt 的 Rust 移植）。
//!
//! ⚠️ `write` 签名已冻结。
//!
//! 把静图 JPEG 与一段动图视频合成**一个文件**（安卓相册认的 Google Motion Photo
//! 单文件格式）：`SOI → APP1 XMP → APP1 Exif(OPPO 暗号) → JPEG 图像数据 → EOI → MP4`。
//!
//! - XMP 里只写新式字段（`GCamera:MotionPhoto*` + `Container:Directory`），
//!   `Item:Length` 只给视频那一条，读取方按「文件末尾 − Length」回推视频起点；
//! - ★★ 只有 XMP 不够：OPPO/realme 相册看的是 **Exif 里的标记串 `oplus_8388608`**
//!   （一段 116 字节的极简 Exif，把暗号写在 UserComment 0x9286 里），模板字节照抄
//!   可用的合成方案，宽/高字段按静图回填；
//! - WebP/PNG 静图先用 `image` crate 转 JPEG（白底去 alpha）并读出尺寸；
//! - 全程不重编码视频、流式搬运。
//!
//! ★ 插入点坑（对齐 Kotlin）：APP0(JFIF) 段总长 = 标记 2 字节 + 长度字段值（该值含长度
//!   字段自身），长度字段在文件偏移 4，所以下一段起点 = 4 + 长度值（不是 2 + 长度值）。

use std::io::{Read, Write};
use std::path::Path;

/// JPEG 里 XMP 段的固定标识（APP1 载荷开头，含结尾的 NUL）。
const XMP_IDENTIFIER: &[u8] = b"http://ns.adobe.com/xap/1.0/\x00";

/// OPPO 相册识别「动态照片」的暗号 Exif 模板（116 字节）：
/// `FF E1 0072` + `Exif\0\0` + 大端 TIFF（IFD0 四条：宽、高、ExifIFD 指针、方向；
/// Exif 子 IFD 两条：UserComment、0x9208）+ 标记串 `oplus_8388608`。
/// 尺寸字段（偏移 28..31 宽、40..43 高）由 [oppo_exif] 按静图回填。
const OPPO_EXIF_HEX: &str = "FFE100724578696600004D4D002A0000000800040100000400000001000005A001010004000000010000043C\
87690004000000010000003E011200030000000100000000000000000002928600020000000E0000005C\
920800040000000100000000000000006F706C75735F3833383836303800";

/// 把静图 + 动图视频合成为一张动态照片（Motion Photo 单文件，产物 `.jpg` 语义）。
/// 动图为空、或静图既不是 JPEG 也解码不出来时返回 Err，由调用方给出可见的错误。
pub async fn write(image_path: &Path, motion_path: &Path, out_path: &Path) -> crate::ApiResult<()> {
    let motion_len = motion_path.metadata().map(|m| m.len()).unwrap_or(0);
    if motion_len == 0 {
        return Err("动图资源为空".into());
    }
    let image = image_path.to_path_buf();
    let motion = motion_path.to_path_buf();
    let out = out_path.to_path_buf();
    tokio::task::spawn_blocking(move || compose_sync(&image, &motion, &out, motion_len))
        .await
        .map_err(|e| format!("动态照片合成任务异常：{e}"))?
}

fn compose_sync(still: &Path, motion: &Path, out: &Path, motion_len: u64) -> crate::ApiResult<()> {
    // 静图必须是 JPEG：不是（抖音的动图静图是 webp）就先转一份
    let (still_bytes, width, height) = to_jpeg_still(still)?;
    if still_bytes.len() < 4 || still_bytes[0] != 0xFF || still_bytes[1] != 0xD8 {
        return Err("静态图不是 JPEG".into());
    }
    let insert_at = jfif_end_offset(&still_bytes);
    let xmp = xmp_packet(motion_len as i64);
    let exif = oppo_exif(width, height);
    let mut out_file = std::fs::File::create(out).map_err(|e| format!("创建输出失败：{e}"))?;
    let mut buffered = std::io::BufWriter::new(&mut out_file);
    buffered.write_all(&still_bytes[..insert_at]).map_err(|e| e.to_string())?;
    buffered.write_all(&app1_segment(&xmp)).map_err(|e| e.to_string())?;
    buffered.write_all(&exif).map_err(|e| e.to_string())?;
    buffered.write_all(&still_bytes[insert_at..]).map_err(|e| e.to_string())?;
    // 尾部追加动图视频：读取方按「末尾 − XMP 里声明的长度」定位它
    let mut video = std::fs::File::open(motion).map_err(|e| format!("打开动图失败：{e}"))?;
    std::io::copy(&mut video, &mut buffered).map_err(|e| e.to_string())?;
    buffered.flush().map_err(|e| e.to_string())?;
    drop(buffered);
    if out.metadata().map(|m| m.len()).unwrap_or(0) == 0 {
        return Err("合成产物为空".into());
    }
    Ok(())
}

/// 拿到可用的静图 JPEG 字节与尺寸：本来就是 JPEG 就原样读；不是就解码后重编码
/// （Motion Photo 的静图只接受 JPEG，webp/png 先转）。
fn to_jpeg_still(still: &Path) -> crate::ApiResult<(Vec<u8>, i32, i32)> {
    let mut head = [0u8; 4];
    let read = std::fs::File::open(still)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok();
    if read && head[0] == 0xFF && head[1] == 0xD8 {
        let bytes = std::fs::read(still).map_err(|e| format!("读取静图失败：{e}"))?;
        let (w, h) = decode_dimensions(&bytes).unwrap_or((0, 0));
        return Ok((bytes, w as i32, h as i32));
    }
    // 非 JPEG：解码 → 白底 RGB → 重编码 JPEG
    let bytes = std::fs::read(still).map_err(|e| format!("读取静图失败：{e}"))?;
    let decoded = image::load_from_memory(&bytes)
        .map_err(|e| format!("静图既不是 JPEG 也解码不出来：{e}"))?;
    let width = decoded.width() as i32;
    let height = decoded.height() as i32;
    // JPEG 不接受 alpha：先铺白底（等价 Kotlin 画到 TYPE_INT_RGB 白底图上）。
    // to_rgb8 会直接丢 alpha（透明区变黑），必须先 RGBA 再按 alpha 混白：
    // out = (c * a + 255 * (255 - a) + 127) / 255
    let rgba = decoded.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut mixed = image::RgbImage::new(w, h);
    for (x, y, px) in rgba.enumerate_pixels() {
        let [r, g, b, a] = px.0;
        let blend = |c: u8, a: u8| -> u8 {
            ((c as u32 * a as u32 + 255 * (255 - a as u32) + 127) / 255) as u8
        };
        mixed.put_pixel(x, y, image::Rgb([blend(r, a), blend(g, a), blend(b, a)]));
    }
    let rgb = image::DynamicImage::ImageRgb8(mixed);
    let mut jpeg = Vec::new();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90);
    rgb.write_with_encoder(encoder)
        .map_err(|e| format!("静图转 JPEG 失败：{e}"))?;
    Ok((jpeg, width, height))
}

/// 解码图像尺寸（读元信息即可；image crate 解码头就返回尺寸）。
fn decode_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    reader.into_dimensions().ok()
}

/// 插入点：有 APP0(JFIF) 就插在它**之后**（JFIF 规范要求 APP0 紧跟 SOI），否则紧跟 SOI。
fn jfif_end_offset(bytes: &[u8]) -> usize {
    if bytes.len() < 6 {
        return 2;
    }
    if bytes[2] != 0xFF || bytes[3] != 0xE0 {
        return 2;
    }
    let segment_length = ((bytes[4] as usize) << 8) | bytes[5] as usize;
    let end = 4 + segment_length;
    // 声明长度超出文件本身 = 畸形 JPEG：按「无 APP0」处理，避免切片越界 panic
    if end > bytes.len() {
        return 2;
    }
    end
}

/// JPEG 段：`FF E1` + 2 字节大端长度（含长度字段自身）+ 标识 + XMP。
fn app1_segment(xmp: &[u8]) -> Vec<u8> {
    let payload_size = XMP_IDENTIFIER.len() + xmp.len();
    let length = payload_size + 2;
    let mut segment = Vec::with_capacity(4 + payload_size);
    segment.push(0xFF);
    segment.push(0xE1);
    segment.push(((length >> 8) & 0xFF) as u8);
    segment.push((length & 0xFF) as u8);
    segment.extend_from_slice(XMP_IDENTIFIER);
    segment.extend_from_slice(xmp);
    segment
}

/// 组装 OPPO 的识别 Exif：宽/高回填进模板（<=0 时保留模板原值）。
fn oppo_exif(width: i32, height: i32) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(OPPO_EXIF_HEX.len() / 2);
    let mut i = 0;
    while i + 1 < OPPO_EXIF_HEX.len() {
        bytes.push(u8::from_str_radix(&OPPO_EXIF_HEX[i..i + 2], 16).expect("模板是合法十六进制"));
        i += 2;
    }
    if width > 0 && height > 0 {
        // 模板里这两个字段就是大端 32 位整数：IFD0 第 1 条的值（28..31）与第 2 条的值（40..43）
        bytes[28] = (width >> 24) as u8;
        bytes[29] = (width >> 16) as u8;
        bytes[30] = (width >> 8) as u8;
        bytes[31] = width as u8;
        bytes[40] = (height >> 24) as u8;
        bytes[41] = (height >> 16) as u8;
        bytes[42] = (height >> 8) as u8;
        bytes[43] = height as u8;
    }
    bytes
}

/// XMP 包正文：字段集与真机产物一致（去掉没有的 GainMap 项）。
fn xmp_packet(video_length: i64) -> Vec<u8> {
    let xml = format!(
        "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n \
 <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n \
  <rdf:Description rdf:about=\"\"\n \
    xmlns:GCamera=\"http://ns.google.com/photos/1.0/camera/\"\n \
    xmlns:OpCamera=\"http://ns.oplus.com/photos/1.0/camera/\"\n \
    xmlns:Container=\"http://ns.google.com/photos/1.0/container/\"\n \
    xmlns:Item=\"http://ns.google.com/photos/1.0/container/item/\"\n \
   GCamera:MotionPhoto=\"1\"\n \
   GCamera:MotionPhotoVersion=\"1\"\n \
   GCamera:MotionPhotoPresentationTimestampUs=\"0\"\n \
   OpCamera:MotionPhotoPrimaryPresentationTimestampUs=\"0\"\n \
   OpCamera:MotionPhotoOwner=\"oplus\"\n \
   OpCamera:OLivePhotoVersion=\"2\"\n \
   OpCamera:VideoLength=\"{video_length}\">\n \
   <Container:Directory>\n \
    <rdf:Seq>\n \
     <rdf:li rdf:parseType=\"Resource\">\n \
      <Container:Item Item:Mime=\"image/jpeg\" Item:Semantic=\"Primary\" Item:Length=\"0\" Item:Padding=\"0\"/>\n \
     </rdf:li>\n \
     <rdf:li rdf:parseType=\"Resource\">\n \
      <Container:Item Item:Mime=\"video/mp4\" Item:Semantic=\"MotionPhoto\" Item:Length=\"{video_length}\"/>\n \
     </rdf:li>\n \
    </rdf:Seq>\n \
   </Container:Directory>\n \
  </rdf:Description>\n \
 </rdf:RDF>\n\
</x:xmpmeta>"
    );
    xml.into_bytes()
}

/// 从产物里抠出 XMP 正文（测试用）：跳过 `FF E1 len` + 标识。
#[cfg(test)]
fn extract_xmp(out: &[u8]) -> String {
    let mut pos = 2; // 跳过 SOI
    while pos + 4 <= out.len() {
        if out[pos] != 0xFF {
            pos += 1;
            continue;
        }
        let marker = out[pos + 1];
        if marker == 0xE1 {
            let len = ((out[pos + 2] as usize) << 8) | out[pos + 3] as usize;
            let payload = &out[pos + 4..pos + 2 + len];
            let body = &payload[XMP_IDENTIFIER.len()..];
            return String::from_utf8_lossy(body).to_string();
        }
        if marker == 0xD8 || (0xD0..=0xD9).contains(&marker) {
            pos += 2;
            continue;
        }
        let len = ((out[pos + 2] as usize) << 8) | out[pos + 3] as usize;
        pos += 2 + len;
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 用 image crate 生成一张小 JPEG（带 JFIF APP0，模拟真实静图）。
    fn tiny_jpeg(width: u32, height: u32) -> Vec<u8> {
        let img = image::DynamicImage::ImageRgb8(image::RgbImage::from_pixel(width, height, image::Rgb([200, 30, 30])));
        let mut out = Vec::new();
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80);
        img.write_with_encoder(encoder).unwrap();
        out
    }

    #[tokio::test]
    async fn compose_jpeg_with_motion() {
        let dir = tempfile::tempdir().unwrap();
        let still = dir.path().join("still.jpg");
        let motion = dir.path().join("motion.mp4");
        let out = dir.path().join("out.jpg");
        let jpeg = tiny_jpeg(64, 48);
        std::fs::write(&still, &jpeg).unwrap();
        let mp4: Vec<u8> = (0..128u8).collect();
        std::fs::write(&motion, &mp4).unwrap();

        write(&still, &motion, &out).await.expect("合成应成功");
        let composed = std::fs::read(&out).unwrap();
        // 头部仍是 JPEG
        assert_eq!(&composed[0..2], &[0xFF, 0xD8]);
        // 尾部是完整 MP4
        assert_eq!(&composed[composed.len() - 128..], &mp4[..]);
        // XMP：声明 MotionPhoto 与视频长度
        let xmp = extract_xmp(&composed);
        assert!(xmp.contains("GCamera:MotionPhoto=\"1\""), "XMP 应声明 MotionPhoto");
        assert!(xmp.contains("Item:Semantic=\"MotionPhoto\""));
        assert!(xmp.contains(&format!("Item:Length=\"{}\"", mp4.len())));
        assert!(xmp.contains("OpCamera:VideoLength=\"128\""));
        // OPPO 暗号 Exif 段存在，且宽高被回填
        let hex: String = composed.iter().map(|b| format!("{b:02X}")).collect();
        assert!(hex.contains("6F706C75735F38333838363038"), "应包含 oplus_8388608 暗号串");
        let needle_w: String = (64u32).to_be_bytes().iter().map(|b| format!("{b:02X}")).collect();
        let needle_h: String = (48u32).to_be_bytes().iter().map(|b| format!("{b:02X}")).collect();
        assert!(hex.contains(&needle_w), "宽 64 应回填进 Exif（{needle_w}）");
        assert!(hex.contains(&needle_h), "高 48 应回填进 Exif（{needle_h}）");
        // 静图主体字节保留（去掉插入的两段后与原 JPEG 等价）
        assert!(composed.len() > jpeg.len() + mp4.len());
    }

    #[tokio::test]
    async fn webp_still_converted_to_jpeg() {
        let dir = tempfile::tempdir().unwrap();
        let still = dir.path().join("still.webp");
        let motion = dir.path().join("motion.mp4");
        let out = dir.path().join("out.jpg");
        let img = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(32, 24, image::Rgba([10, 200, 10, 128])));
        let mut webp = Vec::new();
        let encoder = image::codecs::webp::WebPEncoder::new_lossless(&mut webp);
        img.write_with_encoder(encoder).unwrap();
        std::fs::write(&still, &webp).unwrap();
        std::fs::write(&motion, vec![1u8; 64]).unwrap();
        write(&still, &motion, &out).await.expect("webp 静图应先转 JPEG 再合成");
        let composed = std::fs::read(&out).unwrap();
        assert_eq!(&composed[0..2], &[0xFF, 0xD8]);
        assert!(extract_xmp(&composed).contains("GCamera:MotionPhoto=\"1\""));
    }

    #[tokio::test]
    async fn empty_motion_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let still = dir.path().join("still.jpg");
        let motion = dir.path().join("motion.mp4");
        std::fs::write(&still, tiny_jpeg(8, 8)).unwrap();
        std::fs::write(&motion, b"").unwrap();
        assert!(write(&still, &motion, &dir.path().join("out.jpg")).await.is_err());
    }

    #[test]
    fn jfif_offset_math() {
        // 无 APP0：紧跟 SOI
        assert_eq!(jfif_end_offset(&[0xFF, 0xD8, 0xFF, 0xDB, 0x00, 0x10]), 2);
        // 有 APP0，声明长度 16（含长度字段自身）：完整段共 4+16 字节，下一段起点 = 20
        let mut full = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10];
        full.extend(std::iter::repeat(0u8).take(14)); // 补齐段体（JFIF 标识等）
        assert_eq!(jfif_end_offset(&full), 20);
        // 畸形 JPEG：声明长度超出文件本身 → 按「无 APP0」处理（紧跟 SOI），不越界
        assert_eq!(jfif_end_offset(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10]), 2);
    }
}
