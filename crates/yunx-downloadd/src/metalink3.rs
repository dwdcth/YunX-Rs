use roxmltree::Document;

#[derive(Debug, Clone)]
pub struct MetalinkFile {
    pub name: String,
    pub size: u64,
    pub hashes: Vec<(String, String)>, // (type, hex)
    pub urls: Vec<(String, Option<u32>, String)>, // (location, priority, url)
}

#[derive(Debug, Clone)]
pub struct Metalink {
    pub files: Vec<MetalinkFile>,
}

pub fn is_metalink_v3(data: &[u8]) -> bool {
    let text = String::from_utf8_lossy(data);
    text.contains("<metalink")
        && (text.contains(r#"version="3.0""#)
            || text.contains("version='3.0'")
            || text.contains("http://www.metalinker.org/"))
}

fn normalize_hash_type(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "md5" => Some("md5"),
        "sha-1" | "sha1" => Some("sha-1"),
        "sha-256" | "sha256" => Some("sha-256"),
        "sha-512" | "sha512" => Some("sha-512"),
        _ => None,
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

pub fn parse_metalink_v4(data: &[u8]) -> Result<Metalink, String> {
    let text = std::str::from_utf8(data).map_err(|e| format!("metalink 非 UTF-8: {e}"))?;
    let doc = Document::parse(text).map_err(|e| format!("解析 metalink v4 失败: {e}"))?;
    let mut files = Vec::new();
    for node in doc.descendants().filter(|n| n.has_tag_name("file")) {
        let Some(name) = node.attribute("name").filter(|s| !s.is_empty()) else {
            continue;
        };
        let size = node
            .children()
            .find(|c| c.has_tag_name("size"))
            .and_then(|c| c.text())
            .and_then(|t| t.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let hashes = node
            .children()
            .filter(|c| c.has_tag_name("hash"))
            .filter_map(|c| {
                let ht = c.attribute("type").and_then(normalize_hash_type)?;
                let hv = c.text()?.trim();
                if hv.is_empty() {
                    None
                } else {
                    Some((ht.to_string(), hv.to_string()))
                }
            })
            .collect();
        let urls = node
            .children()
            .filter(|c| c.has_tag_name("url"))
            .filter_map(|c| {
                let u = c.text()?.trim();
                if u.is_empty() {
                    return None;
                }
                let loc = c
                    .attribute("location")
                    .map(|s| s.trim().to_ascii_uppercase())
                    .unwrap_or_default();
                let prio = c.attribute("priority").and_then(|p| p.parse::<u32>().ok());
                Some((loc, prio, u.to_string()))
            })
            .collect();
        files.push(MetalinkFile {
            name: name.to_string(),
            size,
            hashes,
            urls,
        });
    }
    if files.is_empty() {
        return Err("metalink v4 中没有可下载的文件".to_string());
    }
    Ok(Metalink { files })
}

pub fn convert_metalink3_to_v4(data: &[u8]) -> Result<Metalink, String> {
    let text = std::str::from_utf8(data).map_err(|e| format!("metalink v3 非 UTF-8: {e}"))?;
    let doc = Document::parse(text).map_err(|e| format!("解析 metalink v3 失败: {e}"))?;
    let mut files = Vec::new();
    for node in doc.descendants().filter(|n| n.has_tag_name("file")) {
        let Some(name) = node.attribute("name").filter(|s| !s.is_empty()) else {
            continue;
        };
        let size = node
            .children()
            .find(|c| c.has_tag_name("size"))
            .and_then(|c| c.text())
            .and_then(|t| t.trim().parse::<u64>().ok())
            .unwrap_or(0);
        let hashes = node
            .descendants()
            .filter(|c| c.has_tag_name("hash"))
            .filter_map(|c| {
                let ht = c.attribute("type").and_then(normalize_hash_type)?;
                let hv = c.text()?.trim();
                if hv.is_empty() {
                    None
                } else {
                    Some((ht.to_string(), hv.to_string()))
                }
            })
            .collect();
        let urls: Vec<(String, Option<u32>, String)> = node
            .descendants()
            .filter(|c| c.has_tag_name("url"))
            .filter_map(|c| {
                let u = c.text()?.trim();
                if u.is_empty() {
                    return None;
                }
                let loc = c
                    .attribute("location")
                    .map(|s| s.trim().to_ascii_uppercase())
                    .unwrap_or_default();
                let pref = c.attribute("preference").and_then(|p| p.parse::<u32>().ok());
                Some((loc, pref, u.to_string()))
            })
            .collect();
        if urls.is_empty() && size == 0 {
            continue;
        }
        files.push(MetalinkFile {
            name: name.to_string(),
            size,
            hashes,
            urls,
        });
    }
    if files.is_empty() {
        return Err("metalink v3 中没有可下载的文件".to_string());
    }
    Ok(Metalink { files })
}

pub fn marshal_metalink4(m: &Metalink) -> Vec<u8> {
    let mut xml = String::from(
        r#"<?xml version="1.0" encoding="UTF-8"?><metalink xmlns="urn:ietf:params:xml:ns:metalink">"#,
    );
    for f in &m.files {
        xml.push_str(&format!(r#"<file name="{}">"#, xml_escape(&f.name)));
        if f.size > 0 {
            xml.push_str(&format!("<size>{}</size>", f.size));
        }
        for (ht, hv) in &f.hashes {
            xml.push_str(&format!(
                r#"<hash type="{}">{}</hash>"#,
                xml_escape(ht),
                xml_escape(hv)
            ));
        }
        for (loc, prio, u) in &f.urls {
            xml.push_str("<url");
            if !loc.is_empty() {
                xml.push_str(&format!(r#" location="{}""#, xml_escape(loc)));
            }
            if let Some(p) = prio {
                xml.push_str(&format!(r#" priority="{p}""#));
            }
            xml.push('>');
            xml.push_str(&xml_escape(u));
            xml.push_str("</url>");
        }
        xml.push_str("</file>");
    }
    xml.push_str("</metalink>");
    xml.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_v3_to_v4() {
        let v3 = br#"<?xml version="1.0"?>
<metalink version="3.0" xmlns="http://www.metalinker.org/">
  <files>
    <file name="ubuntu.iso">
      <size>1024</size>
      <verification><hashes><hash type="sha256">deadbeef</hash></hashes></verification>
      <resources><url type="http" preference="90" location="cn">https://mirror.example/ubuntu.iso</url></resources>
    </file>
  </files>
</metalink>"#;
        assert!(is_metalink_v3(v3));
        let m = convert_metalink3_to_v4(v3).unwrap();
        assert_eq!(m.files.len(), 1);
        assert_eq!(m.files[0].name, "ubuntu.iso");
        assert_eq!(m.files[0].hashes[0], ("sha-256".into(), "deadbeef".into()));
        let v4 = marshal_metalink4(&m);
        let parsed = parse_metalink_v4(&v4).unwrap();
        assert_eq!(parsed.files[0].urls[0].0, "CN");
        assert_eq!(parsed.files[0].urls[0].1, Some(90));
    }
}
