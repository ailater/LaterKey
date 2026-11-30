//! 剪贴板历史的落盘存储：`~/.config/laterkey/clipboard/` 下一个 JSON 加一个图片目录。
//!
//! 盘上的 JSON 只存文本与图片引用——图片字节内联进 JSON 会让每次写盘膨胀到
//! 几百 MB；图片按条目 id 存独立文件（`images/<id>.png|tiff`），id 不复用且
//! 字节永不变，写一次永久有效。全程「临时文件 + rename」原子写，读写权限
//! 0600：历史里可能有没带 Concealed 标记的敏感文本，至少不给同机其他用户读。
//!
//! 任何一步失败都只打日志不 panic：历史丢了可以重来，后台线程不能挂。

use std::io::Write;
use std::path::{Path, PathBuf};

use laterkey_core::{ClipboardEntry, History, ImageData, ImageFormat};

/// 历史与图片的存放目录（XDG_CONFIG_HOME 优先，HOME 兜底，同 config.toml 的口径）。
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// 解析默认目录；HOME/XDG 都没有时返回 None（调用方退化为纯内存历史）。
    pub fn default_dir() -> Option<Self> {
        let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
            Some(dir) => PathBuf::from(dir),
            None => std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config"))?,
        };
        Some(Self {
            dir: base.join("laterkey/clipboard"),
        })
    }

    /// 测试用：指定目录。
    #[cfg(test)]
    fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn history_file(&self) -> PathBuf {
        self.dir.join("history.json")
    }

    fn images_dir(&self) -> PathBuf {
        self.dir.join("images")
    }

    fn image_path(&self, id: u64, format: ImageFormat) -> PathBuf {
        self.images_dir().join(format!("{}.{}", id, ext(format)))
    }

    /// 从磁盘重建历史。文件缺失/损坏、图片文件丢失都只记日志并降级：
    /// 缺图片的条目整个丢弃（text 只是「图片 宽×高」，留着没法贴回）。
    pub fn load(&self) -> History {
        let text = match std::fs::read_to_string(self.history_file()) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return History::new(),
            Err(e) => {
                info(&format!(
                    "读不了 {}（{e}），从空历史开始",
                    self.history_file().display()
                ));
                return History::new();
            }
        };
        let stored: StoredHistory = match serde_json::from_str(&text) {
            Ok(stored) => stored,
            Err(e) => {
                info(&format!(
                    "{} 解析失败（{e}），从空历史开始",
                    self.history_file().display()
                ));
                return History::new();
            }
        };
        let entries = stored
            .entries
            .into_iter()
            .filter_map(|entry| self.materialize(entry))
            .collect();
        History::restore(stored.next_id, entries)
    }

    /// 落盘条目 → 内存条目：图片从文件读回字节。
    fn materialize(&self, entry: StoredEntry) -> Option<ClipboardEntry> {
        let image = match entry.image {
            None => None,
            Some(img) => {
                let path = self.image_path(entry.id, img.format);
                match std::fs::read(&path) {
                    Ok(bytes) => Some(ImageData {
                        bytes,
                        format: img.format,
                    }),
                    Err(e) => {
                        info(&format!(
                            "图片文件 {} 读不到（{e}），丢弃这条历史",
                            path.display()
                        ));
                        return None;
                    }
                }
            }
        };
        Some(ClipboardEntry {
            id: entry.id,
            text: entry.text,
            captured_at: entry.captured_at,
            source_bundle_id: entry.source_bundle_id,
            image,
        })
    }

    /// 把整份历史写盘：先补缺失的图片文件，再原子写 JSON，最后清孤儿图片。
    pub fn save(&self, history: &History) {
        if let Err(e) = std::fs::create_dir_all(self.images_dir()) {
            info(&format!(
                "建不了图片目录 {}：{e}",
                self.images_dir().display()
            ));
            return;
        }
        for entry in history.entries() {
            let Some(img) = &entry.image else { continue };
            let path = self.image_path(entry.id, img.format);
            if !path.exists() {
                write_atomic(&path, &img.bytes);
            }
        }
        let stored = StoredHistory {
            next_id: history.next_id(),
            entries: history
                .entries()
                .iter()
                .map(|entry| StoredEntry {
                    id: entry.id,
                    text: entry.text.clone(),
                    captured_at: entry.captured_at,
                    source_bundle_id: entry.source_bundle_id.clone(),
                    image: entry
                        .image
                        .as_ref()
                        .map(|img| StoredImage { format: img.format }),
                })
                .collect(),
        };
        match serde_json::to_string_pretty(&stored) {
            Ok(text) => write_atomic(&self.history_file(), text.as_bytes()),
            Err(e) => info(&format!("历史序列化失败：{e}")),
        }
        self.prune_orphans(history);
    }

    /// 清空图片目录。Clear 归零 next_id 后新条目会从小 id 重新分配，不在这里
    /// 当场删掉旧图文件的话，「写一次」会让新条目读到旧图的内容。
    pub fn clear_images(&self) {
        if let Err(e) = std::fs::remove_dir_all(self.images_dir()) {
            if e.kind() != std::io::ErrorKind::NotFound {
                info(&format!("清图片目录失败：{e}"));
            }
        }
    }

    /// 删掉历史里已经没有的图片文件。只碰符合 `<id>.<ext>` 命名的文件，
    /// 用户放进来的别的东西不动。
    fn prune_orphans(&self, history: &History) {
        let live: Vec<u64> = history
            .entries()
            .iter()
            .filter(|e| e.image.is_some())
            .map(|e| e.id)
            .collect();
        let Ok(dir) = std::fs::read_dir(self.images_dir()) else {
            return;
        };
        for item in dir.flatten() {
            let name = item.file_name();
            let Some(name) = name.to_str() else { continue };
            let Some((stem, ext)) = name.rsplit_once('.') else {
                continue;
            };
            let Ok(id) = stem.parse::<u64>() else {
                continue;
            };
            if ext != "png" && ext != "tiff" {
                continue;
            }
            if !live.contains(&id) {
                if let Err(e) = std::fs::remove_file(item.path()) {
                    info(&format!("删孤儿图片 {name} 失败：{e}"));
                }
            }
        }
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredHistory {
    next_id: u64,
    entries: Vec<StoredEntry>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct StoredEntry {
    id: u64,
    text: String,
    captured_at: u64,
    source_bundle_id: String,
    #[serde(default)]
    image: Option<StoredImage>,
}

/// 盘上的图片只有格式，文件名由条目 id + 格式推出（`images/<id>.<ext>`），
/// 不存路径就不会出现引用和文件对不上的两套账。
#[derive(serde::Serialize, serde::Deserialize)]
struct StoredImage {
    format: ImageFormat,
}

fn ext(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "png",
        ImageFormat::Tiff => "tiff",
    }
}

/// 原子写：先写同名临时文件再 rename，进程被杀也只留下完整的新旧之一。
/// 文件权限 0600——历史可能含敏感文本。
fn write_atomic(path: &Path, bytes: &[u8]) {
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_file_name(format!(
        "{}.tmp",
        path.file_name().unwrap_or_default().to_string_lossy()
    ));
    let written = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .and_then(|mut file| file.write_all(bytes).map(|_| file));
    match written {
        Ok(file) => {
            drop(file);
            if let Err(e) = std::fs::rename(&tmp, path) {
                info(&format!("落盘 {} 失败：{e}", path.display()));
                let _ = std::fs::remove_file(&tmp);
            }
        }
        Err(e) => info(&format!("写不了 {}：{e}", tmp.display())),
    }
}

fn info(msg: &str) {
    eprintln!("[laterkey] {msg}");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 独立临时目录：进程号 + 自增序号，测试并行跑也不互相踩。
    fn temp_store() -> (Store, PathBuf) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "laterkey-store-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        (Store::at(dir.clone()), dir)
    }

    fn sample_history() -> History {
        let mut h = History::new();
        h.record("hello", 1000, "com.a").unwrap();
        h.record_image(
            vec![0x89, b'P', b'N', b'G', 1, 2, 3],
            ImageFormat::Png,
            2000,
            "com.b",
            "图片 3×4",
        )
        .unwrap();
        h
    }

    #[test]
    fn round_trip_keeps_entries_and_next_id() {
        let (store, dir) = temp_store();
        let h = sample_history();
        store.save(&h);
        let mut back = store.load();
        assert_eq!(back, h, "条目与 next_id 都原样回来");
        // 恢复后接着分配 id，不与恢复的条目相撞
        let id = back
            .record("new", 3000, "com.c")
            .expect("恢复后的历史还能入库");
        assert!(back.get(id).is_some());
        assert!(dir.join("history.json").exists());
        assert!(dir.join("images").is_dir());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn image_bytes_survive_restart() {
        let (store, dir) = temp_store();
        let h = sample_history();
        store.save(&h);
        let img = store.load().entries()[0].image.clone().unwrap();
        assert_eq!(img.bytes, vec![0x89, b'P', b'N', b'G', 1, 2, 3]);
        assert_eq!(img.format, ImageFormat::Png);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn saved_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let (store, dir) = temp_store();
        store.save(&sample_history());
        for path in [dir.join("history.json"), dir.join("images").join("2.png")] {
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{} 应为 0600", path.display());
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn corrupt_json_starts_empty() {
        let (store, dir) = temp_store();
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("history.json"), "{不是 JSON").unwrap();
        assert!(store.load().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_image_file_drops_only_that_entry() {
        let (store, dir) = temp_store();
        store.save(&sample_history());
        std::fs::remove_file(dir.join("images").join("2.png")).unwrap();
        let back = store.load();
        assert_eq!(back.len(), 1, "丢图条目整个不要，文本条目保留");
        assert_eq!(back.entries()[0].text, "hello");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn save_prunes_orphan_images() {
        let (store, dir) = temp_store();
        store.save(&sample_history());
        // 新历史只剩文本：旧图片文件该被清掉
        let mut text_only = History::new();
        text_only.record("hello", 1000, "com.a").unwrap();
        store.save(&text_only);
        let leftovers: Vec<_> = std::fs::read_dir(dir.join("images"))
            .unwrap()
            .flatten()
            .collect();
        assert!(leftovers.is_empty(), "不应残留：{leftovers:?}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn clear_images_wipes_directory() {
        let (store, dir) = temp_store();
        store.save(&sample_history());
        store.clear_images();
        assert!(!dir.join("images").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn empty_store_dir_is_fine() {
        let (store, dir) = temp_store();
        assert!(store.load().is_empty(), "没落过盘 = 空历史，不报错");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
