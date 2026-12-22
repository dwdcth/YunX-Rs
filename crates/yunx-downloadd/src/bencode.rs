use std::collections::HashMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TorrentFile {
    pub index: i32,
    pub path: String,
    pub length: i64,
}

#[derive(Debug, Clone)]
pub enum BVal {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<BVal>),
    Dict(HashMap<String, BVal>),
}

impl BVal {
    pub fn as_str(&self) -> Option<String> {
        match self {
            BVal::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
            _ => None,
        }
    }
    pub fn as_int(&self) -> Option<i64> {
        match self {
            BVal::Int(n) => Some(*n),
            _ => None,
        }
    }
    pub fn as_list(&self) -> Option<&[BVal]> {
        match self {
            BVal::List(v) => Some(v),
            _ => None,
        }
    }
    pub fn as_dict(&self) -> Option<&HashMap<String, BVal>> {
        match self {
            BVal::Dict(m) => Some(m),
            _ => None,
        }
    }
}

pub fn bdecode(data: &[u8]) -> Result<(BVal, usize), String> {
    if data.is_empty() {
        return Err("bencode: 空数据".to_string());
    }
    match data[0] {
        b'i' => {
            let end = data
                .iter()
                .position(|&b| b == b'e')
                .ok_or_else(|| "bencode: int 未闭合".to_string())?;
            let s = std::str::from_utf8(&data[1..end])
                .map_err(|_| "bencode: int 非 UTF-8".to_string())?;
            let n: i64 = s.parse().map_err(|_| "bencode: int 解析失败".to_string())?;
            Ok((BVal::Int(n), end + 1))
        }
        b'0'..=b'9' => {
            let colon = data
                .iter()
                .position(|&b| b == b':')
                .ok_or_else(|| "bencode: string 缺冒号".to_string())?;
            let s = std::str::from_utf8(&data[..colon])
                .map_err(|_| "bencode: string 长度非数字".to_string())?;
            let len: usize = s
                .parse()
                .map_err(|_| "bencode: string 长度非法".to_string())?;
            let start = colon + 1;
            let end = start.checked_add(len).ok_or_else(|| "bencode: 长度溢出".to_string())?;
            if end > data.len() {
                return Err("bencode: string 长度越界".to_string());
            }
            Ok((BVal::Bytes(data[start..end].to_vec()), end))
        }
        b'l' => {
            let mut pos = 1;
            let mut list = Vec::new();
            while pos < data.len() && data[pos] != b'e' {
                let (v, used) = bdecode(&data[pos..])?;
                list.push(v);
                pos += used;
            }
            if pos >= data.len() {
                return Err("bencode: list 未闭合".to_string());
            }
            Ok((BVal::List(list), pos + 1))
        }
        b'd' => {
            let mut pos = 1;
            let mut map = HashMap::new();
            while pos < data.len() && data[pos] != b'e' {
                let (k, used_k) = bdecode(&data[pos..])?;
                let key = k
                    .as_str()
                    .ok_or_else(|| "bencode: dict 键非字符串".to_string())?;
                pos += used_k;
                let (v, used_v) = bdecode(&data[pos..])?;
                map.insert(key, v);
                pos += used_v;
            }
            if pos >= data.len() {
                return Err("bencode: dict 未闭合".to_string());
            }
            Ok((BVal::Dict(map), pos + 1))
        }
        c => Err(format!("bencode: 未知类型 {:?}", c as char)),
    }
}

pub fn torrent_info(data: &[u8]) -> Result<(String, Vec<TorrentFile>, i64), String> {
    let (root, _) = bdecode(data)?;
    let dict = root.as_dict().ok_or_else(|| "种子根节点不是字典".to_string())?;
    let info = dict
        .get("info")
        .and_then(BVal::as_dict)
        .ok_or_else(|| "种子缺 info".to_string())?;
    let name = info
        .get("name.utf-8")
        .and_then(BVal::as_str)
        .filter(|s| !s.is_empty())
        .or_else(|| info.get("name").and_then(BVal::as_str))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "种子缺 name".to_string())?;

    if let Some(fl) = info.get("files").and_then(BVal::as_list) {
        let mut files = Vec::new();
        let mut total = 0i64;
        for (i, item) in fl.iter().enumerate() {
            let Some(fd) = item.as_dict() else { continue };
            let parts: Vec<String> = fd
                .get("path.utf-8")
                .or_else(|| fd.get("path"))
                .and_then(BVal::as_list)
                .map(|lst| lst.iter().filter_map(BVal::as_str).collect())
                .unwrap_or_default();
            if parts.is_empty() {
                continue;
            }
            let length = fd.get("length").and_then(BVal::as_int).unwrap_or(0);
            files.push(TorrentFile {
                index: (i + 1) as i32,
                path: parts.join("/"),
                length,
            });
            total += length;
        }
        return Ok((name, files, total));
    }

    let length = info.get("length").and_then(BVal::as_int).unwrap_or(0);
    Ok((
        name.clone(),
        vec![TorrentFile {
            index: 1,
            path: name,
            length,
        }],
        length,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_and_multi_file_torrent() {
        let single = b"d4:infod6:lengthi1234e4:name8:test.mp4ee";
        let (name, files, total) = torrent_info(single).unwrap();
        assert_eq!(name, "test.mp4");
        assert_eq!(total, 1234);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].index, 1);

        let multi = b"d4:infod5:filesld6:lengthi10e4:pathl3:sub5:a.txteed6:lengthi20e4:pathl5:b.txteee4:name6:bundleee";
        let (name, files, total) = torrent_info(multi).unwrap();
        assert_eq!(name, "bundle");
        assert_eq!(total, 30);
        assert_eq!(files[0].path, "sub/a.txt");
        assert_eq!(files[1].index, 2);
    }
}
