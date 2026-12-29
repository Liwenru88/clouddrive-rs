use std::collections::BTreeMap;
use std::sync::RwLock;

/// Cookie 状态管理器：自动解析并合并响应头 `Set-Cookie`（如 `__puus` 会话续期）
#[derive(Debug, Default)]
pub struct CookieJarState {
    entries: RwLock<BTreeMap<String, String>>,
}

impl CookieJarState {
    pub fn from_cookie_header(raw: &str) -> Self {
        let mut map = BTreeMap::new();
        for pair in raw.split(';') {
            if let Some((k, v)) = pair.trim().split_once('=') {
                let key = k.trim();
                let val = v.trim();
                if !key.is_empty() {
                    map.insert(key.to_string(), val.to_string());
                }
            }
        }
        Self {
            entries: RwLock::new(map),
        }
    }

    /// 合并一组 HTTP `Set-Cookie` 响应头，返回是否发生了会话字段更新
    pub fn merge_set_cookie_headers<'a, I>(&self, headers: I) -> bool
    where
        I: IntoIterator<Item = &'a str>,
    {
        let Ok(mut map) = self.entries.write() else {
            return false;
        };
        let mut changed = false;
        for header in headers {
            if let Some(first_part) = header.split(';').next() {
                if let Some((k, v)) = first_part.trim().split_once('=') {
                    let key = k.trim();
                    let val = v.trim();
                    if !key.is_empty() && map.get(key).map(|s| s.as_str()) != Some(val) {
                        map.insert(key.to_string(), val.to_string());
                        changed = true;
                    }
                }
            }
        }
        changed
    }

    /// 检查是否包含指定 Cookie 键且值非空
    pub fn contains(&self, key: &str) -> bool {
        self.entries
            .read()
            .ok()
            .and_then(|map| map.get(key).map(|v| !v.is_empty()))
            .unwrap_or(false)
    }

    /// 序列化为发送给夸克 API 与 CDN 的 `Cookie` 请求头
    pub fn to_cookie_header(&self) -> String {
        let Ok(map) = self.entries.read() else {
            return String::new();
        };
        map.iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
}
