//! Content store: items addressed by sha256.
//!
//! Three kinds of entries share one hash index:
//! * published items (passim semantics: max-age, share-limit, flags), kept in `items/`;
//! * pull-through cache entries (size bounded, least recently used eviction), kept in `cache/`;
//! * static sources shared in place (`flat` and `oci-blobs` layouts).
//!
//! Bytes that arrive from outside (a peer, an upstream registry) enter the store only
//! through [`Ingest`], which refuses to make them addressable unless the whole content
//! hashed to the sha256 that was asked for. That is the single place the invariant lives.

use crate::util::{now_secs, random_hex};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::watch;

pub const FLAG_DISABLED: u64 = 1;
pub const FLAG_NEXT_REBOOT: u64 = 2;
pub const NEVER_EXPIRES: u32 = u32::MAX;

#[derive(Debug)]
pub enum StoreError {
    AlreadyExists,
    HashMismatch { expected: String, actual: String },
    TooLarge { limit: u64 },
    Busy,
    NotFound,
    Io(io::Error),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StoreError::AlreadyExists => write!(f, "item already exists"),
            StoreError::HashMismatch { expected, actual } => {
                write!(
                    f,
                    "content hash {actual} does not match expected {expected}"
                )
            }
            StoreError::TooLarge { limit } => {
                write!(f, "item exceeds the size limit of {limit} bytes")
            }
            StoreError::Busy => write!(f, "another transfer of this item is running"),
            StoreError::NotFound => write!(f, "no such item"),
            StoreError::Io(e) => write!(f, "{e}"),
        }
    }
}
impl std::error::Error for StoreError {}
impl From<io::Error> for StoreError {
    fn from(e: io::Error) -> Self {
        StoreError::Io(e)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ItemMeta {
    pub hash: String,
    pub filename: String,
    #[serde(default)]
    pub cmdline: String,
    pub max_age: u32,
    pub share_limit: u32,
    #[serde(default)]
    pub share_count: u32,
    pub size: u64,
    #[serde(default)]
    pub flags: u64,
    pub ctime: i64,
    #[serde(default)]
    pub boot: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    Published,
    Cache,
    Static,
}

#[derive(Debug, Clone, Serialize)]
pub struct ItemInfo {
    pub hash: String,
    pub filename: String,
    pub cmdline: String,
    pub max_age: u32,
    pub share_limit: u32,
    pub share_count: u32,
    pub size: u64,
    pub flags: u64,
    pub ctime: i64,
    pub origin: Origin,
}

#[derive(Debug, Clone, Default)]
pub struct PublishAttrs {
    pub filename: Option<String>,
    pub cmdline: Option<String>,
    pub max_age: Option<u32>,
    pub share_limit: Option<u32>,
    pub flags: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    Flat,
    OciBlobs,
}

#[derive(Debug, Clone)]
enum Entry {
    Item(ItemMeta),
    Cache {
        size: u64,
        last_used: i64,
        persisted: i64,
    },
    Static {
        path: PathBuf,
        size: u64,
        mtime: i64,
        #[allow(dead_code)]
        layout: Layout,
        verified: bool,
    },
}

#[derive(Debug, Clone)]
pub struct Located {
    pub hash: String,
    pub path: PathBuf,
    pub size: u64,
    pub filename: String,
    pub origin: Origin,
}

#[derive(Debug, Clone)]
pub enum Lookup {
    Absent,
    Disabled,
    Found(Located),
}

#[derive(Debug, Clone)]
pub struct StoreConfig {
    pub dir: PathBuf,
    pub max_item_size: u64,
    pub cache_max: u64,
    pub default_max_age: u32,
    pub default_share_limit: u32,
}

impl StoreConfig {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        StoreConfig {
            dir: dir.into(),
            max_item_size: 0,
            cache_max: 20 * 1024 * 1024 * 1024,
            default_max_age: 86400,
            default_share_limit: 5,
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
struct ChecksumEntry {
    size: u64,
    mtime: i64,
    hash: String,
}

struct Inner {
    index: BTreeMap<String, Entry>,
    active: HashSet<String>,
}

pub struct Store {
    cfg: StoreConfig,
    inner: Mutex<Inner>,
    checksums: Mutex<HashMap<String, ChecksumEntry>>,
    boot: Option<String>,
    static_dirs: Mutex<Vec<(PathBuf, Layout)>>,
}

fn items_dir(d: &Path) -> PathBuf {
    d.join("items")
}
fn cache_dir(d: &Path) -> PathBuf {
    d.join("cache")
}
fn tmp_dir(d: &Path) -> PathBuf {
    d.join("tmp")
}

/// Keep only a safe basename.
pub fn sanitize_filename(name: &str, fallback: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control() && *c != '"')
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        fallback.to_string()
    } else {
        cleaned
    }
}

/// Write `data` to `path` atomically (temporary file in the same directory, then rename).
pub fn atomic_write(path: &Path, data: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let dir = path.parent().unwrap_or(Path::new("."));
    let tmp = dir.join(format!(
        ".{}.{}.tmp",
        random_hex(4),
        path.file_name().and_then(|n| n.to_str()).unwrap_or("f")
    ));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

/// An identifier that changes when the machine reboots.
pub fn boot_marker() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|s| format!("id:{}", s.trim()))
    }
    #[cfg(target_os = "macos")]
    {
        let mut tv = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        let mut len = std::mem::size_of::<libc::timeval>();
        let name = std::ffi::CString::new("kern.boottime").ok()?;
        let rc = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                &mut tv as *mut _ as *mut libc::c_void,
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc == 0 {
            Some(format!("t:{}", tv.tv_sec))
        } else {
            None
        }
    }
    #[cfg(windows)]
    {
        let up_ms = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() };
        Some(format!("t:{}", now_secs() - (up_ms / 1000) as i64))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        None
    }
}

/// True when the machine has rebooted since `recorded` was taken.
pub fn rebooted_since(recorded: &str, current: &str) -> bool {
    match (recorded.strip_prefix("t:"), current.strip_prefix("t:")) {
        (Some(a), Some(b)) => match (a.parse::<i64>(), b.parse::<i64>()) {
            (Ok(a), Ok(b)) => b - a > 60,
            _ => recorded != current,
        },
        _ => recorded != current,
    }
}

fn mtime_secs(md: &std::fs::Metadata) -> i64 {
    md.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn is_hash_name(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl Store {
    pub fn open(cfg: StoreConfig) -> Result<Arc<Store>, StoreError> {
        std::fs::create_dir_all(items_dir(&cfg.dir))?;
        std::fs::create_dir_all(cache_dir(&cfg.dir))?;
        std::fs::create_dir_all(tmp_dir(&cfg.dir))?;
        // Anything in tmp is an unfinished transfer. Part files younger than a day are
        // kept so interrupted downloads can resume; the rest is removed.
        if let Ok(rd) = std::fs::read_dir(tmp_dir(&cfg.dir)) {
            for e in rd.flatten() {
                let old = e
                    .metadata()
                    .ok()
                    .map(|m| now_secs() - mtime_secs(&m) > 86400)
                    .unwrap_or(true);
                let is_part = e.file_name().to_string_lossy().ends_with(".part");
                if old || !is_part {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        let mut index = BTreeMap::new();
        // Published items: metadata present and content of the recorded size.
        if let Ok(rd) = std::fs::read_dir(items_dir(&cfg.dir)) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if let Some(h) = name.strip_suffix(".json") {
                    if !is_hash_name(h) {
                        continue;
                    }
                    let meta: Option<ItemMeta> = std::fs::read(e.path())
                        .ok()
                        .and_then(|b| serde_json::from_slice(&b).ok());
                    let content = items_dir(&cfg.dir).join(h);
                    match (meta, std::fs::metadata(&content)) {
                        (Some(m), Ok(md)) if md.len() == m.size && m.hash == h => {
                            index.insert(h.to_string(), Entry::Item(m));
                        }
                        _ => {
                            let _ = std::fs::remove_file(e.path());
                            let _ = std::fs::remove_file(content);
                        }
                    }
                } else if is_hash_name(&name) {
                    let meta_path = items_dir(&cfg.dir).join(format!("{name}.json"));
                    if !meta_path.exists() {
                        let _ = std::fs::remove_file(e.path());
                    }
                } else if !name.ends_with(".json") {
                    let _ = std::fs::remove_file(e.path());
                }
            }
        }
        if let Ok(rd) = std::fs::read_dir(cache_dir(&cfg.dir)) {
            for e in rd.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if !is_hash_name(&name) {
                    let _ = std::fs::remove_file(e.path());
                    continue;
                }
                if index.contains_key(&name) {
                    continue;
                }
                if let Ok(md) = e.metadata() {
                    let t = mtime_secs(&md);
                    index.insert(
                        name,
                        Entry::Cache {
                            size: md.len(),
                            last_used: t,
                            persisted: t,
                        },
                    );
                }
            }
        }
        let checksums: HashMap<String, ChecksumEntry> =
            std::fs::read(cfg.dir.join("checksums.json"))
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_default();
        Ok(Arc::new(Store {
            cfg,
            inner: Mutex::new(Inner {
                index,
                active: HashSet::new(),
            }),
            checksums: Mutex::new(checksums),
            boot: boot_marker(),
            static_dirs: Mutex::new(vec![]),
        }))
    }

    pub fn config(&self) -> &StoreConfig {
        &self.cfg
    }

    fn item_path(&self, hash: &str) -> PathBuf {
        items_dir(&self.cfg.dir).join(hash)
    }
    fn item_meta_path(&self, hash: &str) -> PathBuf {
        items_dir(&self.cfg.dir).join(format!("{hash}.json"))
    }
    fn cache_path(&self, hash: &str) -> PathBuf {
        cache_dir(&self.cfg.dir).join(hash)
    }

    fn pending_reboot(&self, m: &ItemMeta) -> bool {
        if m.flags & FLAG_NEXT_REBOOT == 0 {
            return false;
        }
        match (&m.boot, &self.boot) {
            (Some(rec), Some(cur)) => !rebooted_since(rec, cur),
            _ => false,
        }
    }

    /// True when `hash` is present, whatever its flags.
    pub fn contains(&self, hash: &str) -> bool {
        self.inner.lock().unwrap().index.contains_key(hash)
    }

    /// True when some shareable entry's hash starts with the 60 character `prefix`.
    /// Used to answer DNS-SD subtype queries without keeping per-item records.
    pub fn has_shareable_prefix(&self, prefix: &str) -> bool {
        let g = self.inner.lock().unwrap();
        for (h, e) in g.index.range(prefix.to_string()..) {
            if !h.starts_with(prefix) {
                break;
            }
            if self.shareable(e) {
                return true;
            }
        }
        false
    }

    fn shareable(&self, e: &Entry) -> bool {
        match e {
            Entry::Item(m) => m.flags & FLAG_DISABLED == 0 && !self.pending_reboot(m),
            _ => true,
        }
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().index.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Look an entry up without verifying static content.
    pub fn lookup(&self, hash: &str) -> Lookup {
        let g = self.inner.lock().unwrap();
        match g.index.get(hash) {
            None => Lookup::Absent,
            Some(Entry::Item(m)) => {
                if self.pending_reboot(m) {
                    Lookup::Absent
                } else if m.flags & FLAG_DISABLED != 0 {
                    Lookup::Disabled
                } else {
                    Lookup::Found(Located {
                        hash: hash.to_string(),
                        path: self.item_path(hash),
                        size: m.size,
                        filename: m.filename.clone(),
                        origin: Origin::Published,
                    })
                }
            }
            Some(Entry::Cache { size, .. }) => Lookup::Found(Located {
                hash: hash.to_string(),
                path: self.cache_path(hash),
                size: *size,
                filename: hash.to_string(),
                origin: Origin::Cache,
            }),
            Some(Entry::Static { path, size, .. }) => Lookup::Found(Located {
                hash: hash.to_string(),
                path: path.clone(),
                size: *size,
                filename: path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_else(|| hash.to_string()),
                origin: Origin::Static,
            }),
        }
    }

    /// Like [`lookup`](Self::lookup), but verifies a static entry before it is first served
    /// and again if the file changed on disk since it was verified.
    pub async fn lookup_verified(self: &Arc<Self>, hash: &str) -> Lookup {
        let st = {
            let g = self.inner.lock().unwrap();
            match g.index.get(hash) {
                Some(Entry::Static {
                    path,
                    size,
                    mtime,
                    verified,
                    ..
                }) => Some((path.clone(), *size, *mtime, *verified)),
                _ => None,
            }
        };
        if let Some((path, size, mtime, verified)) = st {
            let md = match std::fs::metadata(&path) {
                Ok(m) => m,
                Err(_) => {
                    self.inner.lock().unwrap().index.remove(hash);
                    return Lookup::Absent;
                }
            };
            let changed = md.len() != size || mtime_secs(&md) != mtime;
            if !verified || changed {
                let p = path.clone();
                let actual = tokio::task::spawn_blocking(move || hash_file(&p))
                    .await
                    .ok()
                    .and_then(|r| r.ok());
                let mut g = self.inner.lock().unwrap();
                if actual.as_deref() == Some(hash) {
                    if let Some(Entry::Static {
                        size,
                        mtime,
                        verified,
                        ..
                    }) = g.index.get_mut(hash)
                    {
                        *size = md.len();
                        *mtime = mtime_secs(&md);
                        *verified = true;
                    }
                } else {
                    g.index.remove(hash);
                    return Lookup::Absent;
                }
            }
        }
        self.lookup(hash)
    }

    /// Note a use for LRU purposes.
    pub fn touch(&self, hash: &str) {
        let mut g = self.inner.lock().unwrap();
        if let Some(Entry::Cache {
            last_used,
            persisted,
            ..
        }) = g.index.get_mut(hash)
        {
            let now = now_secs();
            *last_used = now;
            if now - *persisted > 60 {
                *persisted = now;
                let p = self.cache_path(hash);
                drop(g);
                if let Ok(f) = std::fs::OpenOptions::new().write(true).open(p) {
                    let _ = f.set_modified(std::time::SystemTime::now());
                }
            }
        }
    }

    pub fn list(&self) -> Vec<ItemInfo> {
        let g = self.inner.lock().unwrap();
        g.index
            .iter()
            .map(|(h, e)| match e {
                Entry::Item(m) => ItemInfo {
                    hash: h.clone(),
                    filename: m.filename.clone(),
                    cmdline: m.cmdline.clone(),
                    max_age: m.max_age,
                    share_limit: m.share_limit,
                    share_count: m.share_count,
                    size: m.size,
                    flags: m.flags,
                    ctime: m.ctime,
                    origin: Origin::Published,
                },
                Entry::Cache {
                    size, last_used, ..
                } => ItemInfo {
                    hash: h.clone(),
                    filename: h.clone(),
                    cmdline: String::new(),
                    max_age: NEVER_EXPIRES,
                    share_limit: 0,
                    share_count: 0,
                    size: *size,
                    flags: 0,
                    ctime: *last_used,
                    origin: Origin::Cache,
                },
                Entry::Static {
                    path, size, mtime, ..
                } => ItemInfo {
                    hash: h.clone(),
                    filename: path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    cmdline: String::new(),
                    max_age: NEVER_EXPIRES,
                    share_limit: 0,
                    share_count: 0,
                    size: *size,
                    flags: 0,
                    ctime: *mtime,
                    origin: Origin::Static,
                },
            })
            .collect()
    }

    pub fn cache_bytes(&self) -> u64 {
        let g = self.inner.lock().unwrap();
        g.index
            .values()
            .map(|e| match e {
                Entry::Cache { size, .. } => *size,
                _ => 0,
            })
            .sum()
    }

    /// Record a completed upload. Returns true when the item reached its share limit and
    /// was removed.
    pub fn record_served(&self, hash: &str) -> bool {
        let mut remove = false;
        {
            let mut g = self.inner.lock().unwrap();
            if let Some(Entry::Item(m)) = g.index.get_mut(hash) {
                m.share_count = m.share_count.saturating_add(1);
                if m.share_limit > 0 && m.share_count >= m.share_limit {
                    remove = true;
                } else {
                    let json = serde_json::to_vec_pretty(m).unwrap_or_default();
                    let _ = atomic_write(&self.item_meta_path(hash), &json);
                }
            }
        }
        if remove {
            let _ = self.unpublish(hash);
        }
        remove
    }

    /// Delete a published item (or a cache entry).
    pub fn unpublish(&self, hash: &str) -> Result<(), StoreError> {
        let removed = self.inner.lock().unwrap().index.remove(hash);
        match removed {
            None => Err(StoreError::NotFound),
            Some(Entry::Item(_)) => {
                let _ = std::fs::remove_file(self.item_meta_path(hash));
                let _ = std::fs::remove_file(self.item_path(hash));
                Ok(())
            }
            Some(Entry::Cache { .. }) => {
                let _ = std::fs::remove_file(self.cache_path(hash));
                Ok(())
            }
            Some(Entry::Static { .. }) => Ok(()),
        }
    }

    /// Set or clear flag bits on a published item.
    pub fn set_flags(&self, hash: &str, flags: u64) -> Result<(), StoreError> {
        let mut g = self.inner.lock().unwrap();
        match g.index.get_mut(hash) {
            Some(Entry::Item(m)) => {
                m.flags = flags;
                let json = serde_json::to_vec_pretty(m).unwrap_or_default();
                atomic_write(&self.item_meta_path(hash), &json)?;
                Ok(())
            }
            _ => Err(StoreError::NotFound),
        }
    }

    /// Delete published items older than their max-age. Returns the removed hashes.
    pub fn expire(&self) -> Vec<String> {
        let now = now_secs();
        let dead: Vec<String> = {
            let g = self.inner.lock().unwrap();
            g.index
                .iter()
                .filter_map(|(h, e)| match e {
                    Entry::Item(m)
                        if m.max_age != NEVER_EXPIRES
                            && m.ctime.saturating_add(m.max_age as i64) <= now =>
                    {
                        Some(h.clone())
                    }
                    _ => None,
                })
                .collect()
        };
        for h in &dead {
            let _ = self.unpublish(h);
        }
        dead
    }

    /// Evict least recently used cache entries until the cache fits its bound.
    /// `keep` is never evicted.
    pub fn evict_to_fit(&self, keep: Option<&str>) -> Vec<String> {
        let mut evicted = vec![];
        loop {
            let victim = {
                let g = self.inner.lock().unwrap();
                let total: u64 = g
                    .index
                    .values()
                    .map(|e| {
                        if let Entry::Cache { size, .. } = e {
                            *size
                        } else {
                            0
                        }
                    })
                    .sum();
                if total <= self.cfg.cache_max {
                    break;
                }
                g.index
                    .iter()
                    .filter_map(|(h, e)| match e {
                        Entry::Cache { last_used, .. } if Some(h.as_str()) != keep => {
                            Some((*last_used, h.clone()))
                        }
                        _ => None,
                    })
                    .min()
                    .map(|(_, h)| h)
            };
            match victim {
                Some(h) => {
                    let _ = self.unpublish(&h);
                    evicted.push(h);
                }
                None => break,
            }
        }
        evicted
    }

    // ---- static sources -------------------------------------------------------------

    pub fn set_static_dirs(&self, dirs: Vec<(PathBuf, Layout)>) {
        *self.static_dirs.lock().unwrap() = dirs;
    }

    /// Re-scan the configured static directories. Blocking: call from a blocking thread.
    pub fn rescan_static(&self) {
        let dirs = self.static_dirs.lock().unwrap().clone();
        let mut found: Vec<(String, Entry)> = vec![];
        let mut cs_seen: HashSet<String> = HashSet::new();
        let mut cs_new: Vec<(String, ChecksumEntry)> = vec![];
        for (dir, layout) in dirs {
            match layout {
                Layout::OciBlobs => {
                    let mut roots = vec![dir.clone()];
                    for sub in ["sha256", "blobs/sha256"] {
                        let p = dir.join(sub);
                        if p.is_dir() {
                            roots.push(p);
                        }
                    }
                    for root in roots {
                        let Ok(rd) = std::fs::read_dir(&root) else {
                            continue;
                        };
                        for e in rd.flatten() {
                            let name = e.file_name().to_string_lossy().to_string();
                            let h = name
                                .strip_prefix("sha256:")
                                .or_else(|| name.strip_prefix("sha256-"))
                                .unwrap_or(&name)
                                .to_ascii_lowercase();
                            if !is_hash_name(&h) {
                                continue;
                            }
                            let Ok(md) = e.metadata() else { continue };
                            if !md.is_file() {
                                continue;
                            }
                            found.push((
                                h,
                                Entry::Static {
                                    path: e.path(),
                                    size: md.len(),
                                    mtime: mtime_secs(&md),
                                    layout,
                                    verified: false,
                                },
                            ));
                        }
                    }
                }
                Layout::Flat => {
                    let mut stack = vec![dir.clone()];
                    while let Some(d) = stack.pop() {
                        let Ok(rd) = std::fs::read_dir(&d) else {
                            continue;
                        };
                        for e in rd.flatten() {
                            let Ok(md) = e.metadata() else { continue };
                            if md.is_dir() {
                                stack.push(e.path());
                                continue;
                            }
                            if !md.is_file() {
                                continue;
                            }
                            let key = e.path().to_string_lossy().to_string();
                            let mt = mtime_secs(&md);
                            cs_seen.insert(key.clone());
                            let cached = self
                                .checksums
                                .lock()
                                .unwrap()
                                .get(&key)
                                .filter(|c| c.size == md.len() && c.mtime == mt)
                                .cloned();
                            let hash = match cached {
                                Some(c) => c.hash,
                                None => match hash_file(&e.path()) {
                                    Ok(h) => {
                                        cs_new.push((
                                            key.clone(),
                                            ChecksumEntry {
                                                size: md.len(),
                                                mtime: mt,
                                                hash: h.clone(),
                                            },
                                        ));
                                        h
                                    }
                                    Err(_) => continue,
                                },
                            };
                            found.push((
                                hash,
                                Entry::Static {
                                    path: e.path(),
                                    size: md.len(),
                                    mtime: mt,
                                    layout,
                                    verified: true,
                                },
                            ));
                        }
                    }
                }
            }
        }
        {
            let mut cs = self.checksums.lock().unwrap();
            for (k, v) in cs_new {
                cs.insert(k, v);
            }
            cs.retain(|k, _| cs_seen.contains(k));
            let json = serde_json::to_vec(&*cs).unwrap_or_default();
            let _ = atomic_write(&self.cfg.dir.join("checksums.json"), &json);
        }
        let mut g = self.inner.lock().unwrap();
        g.index.retain(|_, e| !matches!(e, Entry::Static { .. }));
        for (h, e) in found {
            // Published and cached copies win over a static source of the same content.
            g.index.entry(h).or_insert(e);
        }
    }

    // ---- publishing (local content) -------------------------------------------------

    /// Publish a local file. The hash is computed here; the caller does not supply it.
    pub async fn publish_path(
        self: &Arc<Self>,
        path: &Path,
        attrs: PublishAttrs,
    ) -> Result<ItemMeta, StoreError> {
        let mut attrs = attrs;
        if attrs.filename.is_none() {
            attrs.filename = path.file_name().map(|n| n.to_string_lossy().to_string());
        }
        let f = tokio::fs::File::open(path).await?;
        self.publish_reader(f, attrs).await
    }

    pub async fn publish_reader<R: AsyncRead + Unpin>(
        self: &Arc<Self>,
        mut reader: R,
        attrs: PublishAttrs,
    ) -> Result<ItemMeta, StoreError> {
        let mut ing = Ingest::begin_local(self.clone(), attrs).await?;
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = reader.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            ing.write(&buf[..n]).await?;
        }
        ing.finish().await
    }

    fn insert_item(&self, meta: &ItemMeta) -> Result<(), StoreError> {
        let json = serde_json::to_vec_pretty(meta).unwrap_or_default();
        atomic_write(&self.item_meta_path(&meta.hash), &json)?;
        self.inner
            .lock()
            .unwrap()
            .index
            .insert(meta.hash.clone(), Entry::Item(meta.clone()));
        Ok(())
    }

    pub fn item_meta(&self, hash: &str) -> Option<ItemMeta> {
        match self.inner.lock().unwrap().index.get(hash) {
            Some(Entry::Item(m)) => Some(m.clone()),
            _ => None,
        }
    }
}

pub fn hash_file(path: &Path) -> io::Result<String> {
    use std::io::Read;
    let mut f = std::fs::File::open(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(hex::encode(h.finalize()))
}

/// Where verified bytes end up.
#[derive(Clone)]
pub enum Target {
    /// A published item with the given attributes.
    Item(PublishAttrs),
    /// The pull-through cache.
    Cache,
    /// A plain file (command-line fetch); the store is not involved.
    File(PathBuf),
}

enum Expect {
    Hash(String),
    /// Content published from a local file: the hash is whatever the bytes hash to.
    Local,
}

/// Progress of an ingest, observable by readers that tail the partial file.
#[derive(Debug, Clone, PartialEq)]
pub enum Progress {
    /// `generation` changes whenever data already written was thrown away.
    Running {
        written: u64,
        total: Option<u64>,
        generation: u64,
    },
    Done,
    Failed(String),
}

/// A write session for one object. The only way externally supplied bytes become
/// addressable: [`finish`](Ingest::finish) fails unless the full content hashed to the
/// expected sha256, and a failed or dropped ingest leaves nothing behind.
pub struct Ingest {
    store: Option<Arc<Store>>,
    expect: Expect,
    target: Target,
    file: Option<tokio::fs::File>,
    part: PathBuf,
    hasher: Sha256,
    written: u64,
    max: u64,
    keep: bool,
    done: bool,
    guard: Option<String>,
    progress: Option<watch::Sender<Progress>>,
    total: Option<u64>,
    generation: u64,
}

impl Ingest {
    /// Begin receiving content that must hash to `expected`. An earlier interrupted
    /// transfer of the same hash is resumed.
    pub async fn begin(
        store: Arc<Store>,
        expected: &str,
        target: Target,
    ) -> Result<Ingest, StoreError> {
        let expected = expected.to_ascii_lowercase();
        let max = store.cfg.max_item_size;
        let (part, guard) = match &target {
            Target::File(p) => (p.with_extension("ubique-part"), None),
            _ => {
                let mut g = store.inner.lock().unwrap();
                if !g.active.insert(expected.clone()) {
                    return Err(StoreError::Busy);
                }
                (
                    tmp_dir(&store.cfg.dir).join(format!("{expected}.part")),
                    Some(expected.clone()),
                )
            }
        };
        let mut ing = Ingest {
            store: Some(store),
            expect: Expect::Hash(expected),
            target,
            file: None,
            part,
            hasher: Sha256::new(),
            written: 0,
            max,
            keep: false,
            done: false,
            guard,
            progress: None,
            total: None,
            generation: 0,
        };
        ing.open_resume().await?;
        Ok(ing)
    }

    /// Like [`begin`](Self::begin) for a destination that is a plain file (no store).
    pub async fn begin_file(expected: &str, dest: PathBuf, max: u64) -> Result<Ingest, StoreError> {
        let mut ing = Ingest {
            store: None,
            expect: Expect::Hash(expected.to_ascii_lowercase()),
            part: dest.with_extension("ubique-part"),
            target: Target::File(dest),
            file: None,
            hasher: Sha256::new(),
            written: 0,
            max,
            keep: false,
            done: false,
            guard: None,
            progress: None,
            total: None,
            generation: 0,
        };
        ing.open_resume().await?;
        Ok(ing)
    }

    /// Begin receiving local content whose hash is not known in advance (publishing).
    pub async fn begin_local(store: Arc<Store>, attrs: PublishAttrs) -> Result<Ingest, StoreError> {
        let part = tmp_dir(&store.cfg.dir).join(format!("local-{}.tmp", random_hex(8)));
        let max = store.cfg.max_item_size;
        let file = tokio::fs::File::create(&part).await?;
        Ok(Ingest {
            store: Some(store),
            expect: Expect::Local,
            target: Target::Item(attrs),
            file: Some(file),
            part,
            hasher: Sha256::new(),
            written: 0,
            max,
            keep: false,
            done: false,
            guard: None,
            progress: None,
            total: None,
            generation: 0,
        })
    }

    async fn open_resume(&mut self) -> Result<(), StoreError> {
        if let Some(parent) = self.part.parent() {
            let _ = tokio::fs::create_dir_all(parent).await;
        }
        if let Ok(mut f) = tokio::fs::File::open(&self.part).await {
            let mut buf = vec![0u8; 256 * 1024];
            loop {
                let n = f.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                self.hasher.update(&buf[..n]);
                self.written += n as u64;
            }
        }
        let f = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.part)
            .await?;
        self.file = Some(f);
        Ok(())
    }

    /// Bytes already present (resume offset).
    pub fn offset(&self) -> u64 {
        self.written
    }

    pub fn part_path(&self) -> &Path {
        &self.part
    }

    pub fn set_progress(&mut self, tx: watch::Sender<Progress>) {
        if let Progress::Running { generation, .. } = &*tx.borrow() {
            self.generation = *generation;
        }
        self.progress = Some(tx);
        self.publish_progress();
    }

    pub fn set_total(&mut self, total: Option<u64>) {
        self.total = total;
        self.publish_progress();
    }

    fn publish_progress(&self) {
        if let Some(tx) = &self.progress {
            let _ = tx.send(Progress::Running {
                written: self.written,
                total: self.total,
                generation: self.generation,
            });
        }
    }

    /// Discard everything received so far and start again from zero.
    pub async fn restart(&mut self) -> Result<(), StoreError> {
        self.file = None;
        let f = tokio::fs::File::create(&self.part).await?;
        self.file = Some(f);
        self.hasher = Sha256::new();
        self.written = 0;
        self.generation += 1;
        self.publish_progress();
        Ok(())
    }

    pub async fn write(&mut self, data: &[u8]) -> Result<(), StoreError> {
        if self.max > 0 && self.written + data.len() as u64 > self.max {
            return Err(StoreError::TooLarge { limit: self.max });
        }
        let f = self.file.as_mut().expect("ingest file open");
        f.write_all(data).await?;
        if self.progress.is_some() {
            f.flush().await?;
        }
        self.hasher.update(data);
        self.written += data.len() as u64;
        self.publish_progress();
        Ok(())
    }

    /// Keep the partial data for a later resume instead of deleting it when dropped.
    pub fn keep_partial(mut self) {
        self.keep = true;
    }

    /// Verify and commit. On a hash mismatch nothing becomes addressable and the partial
    /// data is deleted.
    pub async fn finish(self) -> Result<ItemMeta, StoreError> {
        self.finish_then(|_| {}).await
    }

    /// Like [`finish`](Self::finish), running `on_ok` after the content became addressable
    /// but before readers that tail the transfer are told it is complete.
    pub async fn finish_then(
        mut self,
        on_ok: impl FnOnce(&ItemMeta),
    ) -> Result<ItemMeta, StoreError> {
        if let Some(mut f) = self.file.take() {
            f.flush().await?;
            f.sync_all().await?;
        }
        let actual = hex::encode(self.hasher.clone().finalize());
        let hash = match &self.expect {
            Expect::Hash(h) => {
                if &actual != h {
                    let err = StoreError::HashMismatch {
                        expected: h.clone(),
                        actual,
                    };
                    // Readers that tail the partial file must not trust what they saw.
                    self.generation += 1;
                    self.written = 0;
                    self.total = None;
                    self.publish_progress();
                    return Err(err); // Drop removes the partial file
                }
                h.clone()
            }
            Expect::Local => actual,
        };
        let size = self.written;
        let ctime = now_secs();
        let meta = |filename: &str, a: &PublishAttrs, st: &Store| ItemMeta {
            hash: hash.clone(),
            filename: sanitize_filename(filename, &hash),
            cmdline: a.cmdline.clone().unwrap_or_default(),
            max_age: a.max_age.unwrap_or(st.cfg.default_max_age),
            share_limit: a.share_limit.unwrap_or(st.cfg.default_share_limit),
            share_count: 0,
            size,
            flags: a.flags,
            ctime,
            boot: if a.flags & FLAG_NEXT_REBOOT != 0 {
                st.boot.clone()
            } else {
                None
            },
        };
        let result = match &self.target {
            Target::File(dest) => {
                std::fs::rename(&self.part, dest)?;
                ItemMeta {
                    hash: hash.clone(),
                    filename: dest
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_default(),
                    cmdline: String::new(),
                    max_age: NEVER_EXPIRES,
                    share_limit: 0,
                    share_count: 0,
                    size,
                    flags: 0,
                    ctime,
                    boot: None,
                }
            }
            Target::Cache => {
                let st = self.store.as_ref().unwrap().clone();
                if st.cfg.cache_max > 0 && size > st.cfg.cache_max {
                    return Err(StoreError::TooLarge {
                        limit: st.cfg.cache_max,
                    });
                }
                let dest = st.cache_path(&hash);
                std::fs::rename(&self.part, &dest)?;
                {
                    let mut g = st.inner.lock().unwrap();
                    let now = now_secs();
                    // A published item of the same content keeps priority.
                    if !matches!(g.index.get(&hash), Some(Entry::Item(_))) {
                        g.index.insert(
                            hash.clone(),
                            Entry::Cache {
                                size,
                                last_used: now,
                                persisted: now,
                            },
                        );
                    }
                }
                st.evict_to_fit(Some(&hash));
                meta(&hash, &PublishAttrs::default(), &st)
            }
            Target::Item(attrs) => {
                let st = self.store.as_ref().unwrap().clone();
                if matches!(
                    st.inner.lock().unwrap().index.get(&hash),
                    Some(Entry::Item(_))
                ) {
                    return Err(StoreError::AlreadyExists);
                }
                let name = attrs.filename.clone().unwrap_or_else(|| hash.clone());
                let m = meta(&name, attrs, &st);
                // Content first, metadata second: content without metadata is not addressable
                // and is removed at the next start.
                let dest = st.item_path(&hash);
                std::fs::rename(&self.part, &dest)?;
                // Moving an item out of the cache replaces the cache entry.
                {
                    let mut g = st.inner.lock().unwrap();
                    if matches!(g.index.get(&hash), Some(Entry::Cache { .. })) {
                        g.index.remove(&hash);
                        let _ = std::fs::remove_file(st.cache_path(&hash));
                    }
                }
                st.insert_item(&m)?;
                m
            }
        };
        self.done = true;
        on_ok(&result);
        if let Some(tx) = &self.progress {
            let _ = tx.send(Progress::Done);
        }
        Ok(result)
    }
}

impl Drop for Ingest {
    fn drop(&mut self) {
        if let (Some(st), Some(g)) = (&self.store, &self.guard) {
            st.inner.lock().unwrap().active.remove(g);
        }
        if !self.done && !self.keep {
            self.file = None;
            let _ = std::fs::remove_file(&self.part);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::sha256_hex;

    fn store(dir: &Path) -> Arc<Store> {
        Store::open(StoreConfig::new(dir)).unwrap()
    }

    #[tokio::test]
    async fn publish_lookup_unpublish() {
        let td = tempfile::tempdir().unwrap();
        let s = store(td.path());
        let f = td.path().join("hello.txt");
        std::fs::write(&f, b"hello world").unwrap();
        let m = s.publish_path(&f, PublishAttrs::default()).await.unwrap();
        assert_eq!(m.hash, sha256_hex(b"hello world"));
        assert_eq!(m.filename, "hello.txt");
        assert_eq!(m.max_age, 86400);
        assert_eq!(m.share_limit, 5);
        assert!(matches!(s.lookup(&m.hash), Lookup::Found(_)));
        assert!(s.has_shareable_prefix(&m.hash[..60]));
        // publishing twice is an "already exists" error
        let again = s.publish_path(&f, PublishAttrs::default()).await;
        assert!(matches!(again, Err(StoreError::AlreadyExists)));
        s.unpublish(&m.hash).unwrap();
        assert!(matches!(s.lookup(&m.hash), Lookup::Absent));
        assert!(matches!(s.unpublish(&m.hash), Err(StoreError::NotFound)));
    }

    #[tokio::test]
    async fn survives_restart_and_drops_orphans() {
        let td = tempfile::tempdir().unwrap();
        let hash;
        {
            let s = store(td.path());
            let f = td.path().join("a.bin");
            std::fs::write(&f, b"persist me").unwrap();
            hash = s
                .publish_path(&f, PublishAttrs::default())
                .await
                .unwrap()
                .hash;
        }
        // content without metadata is removed, never addressable
        let orphan = "b".repeat(64);
        std::fs::write(td.path().join("items").join(&orphan), b"x").unwrap();
        let s = store(td.path());
        assert!(matches!(s.lookup(&hash), Lookup::Found(_)));
        assert!(matches!(s.lookup(&orphan), Lookup::Absent));
        assert!(!td.path().join("items").join(&orphan).exists());
    }

    #[tokio::test]
    async fn disabled_and_next_reboot() {
        let td = tempfile::tempdir().unwrap();
        let s = store(td.path());
        let f = td.path().join("a.bin");
        std::fs::write(&f, b"abc").unwrap();
        let m = s.publish_path(&f, PublishAttrs::default()).await.unwrap();
        s.set_flags(&m.hash, FLAG_DISABLED).unwrap();
        assert!(matches!(s.lookup(&m.hash), Lookup::Disabled));
        assert!(!s.has_shareable_prefix(&m.hash[..60]));
        let f2 = td.path().join("b.bin");
        std::fs::write(&f2, b"abcd").unwrap();
        let m2 = s
            .publish_path(
                &f2,
                PublishAttrs {
                    flags: FLAG_NEXT_REBOOT,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        if s.boot.is_some() {
            assert!(matches!(s.lookup(&m2.hash), Lookup::Absent));
        }
    }

    #[tokio::test]
    async fn share_limit_deletes() {
        let td = tempfile::tempdir().unwrap();
        let s = store(td.path());
        let f = td.path().join("a.bin");
        std::fs::write(&f, b"limited").unwrap();
        let m = s
            .publish_path(
                &f,
                PublishAttrs {
                    share_limit: Some(2),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(!s.record_served(&m.hash));
        assert_eq!(s.item_meta(&m.hash).unwrap().share_count, 1);
        assert!(s.record_served(&m.hash));
        assert!(matches!(s.lookup(&m.hash), Lookup::Absent));
        assert!(!s.item_path(&m.hash).exists());
    }

    #[tokio::test]
    async fn expiry_by_max_age() {
        let td = tempfile::tempdir().unwrap();
        let s = store(td.path());
        let f = td.path().join("a.bin");
        std::fs::write(&f, b"old").unwrap();
        let m = s
            .publish_path(
                &f,
                PublishAttrs {
                    max_age: Some(0),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(s.expire(), vec![m.hash.clone()]);
        let f2 = td.path().join("b.bin");
        std::fs::write(&f2, b"forever").unwrap();
        s.publish_path(
            &f2,
            PublishAttrs {
                max_age: Some(NEVER_EXPIRES),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert!(s.expire().is_empty());
    }

    #[tokio::test]
    async fn max_item_size_enforced() {
        let td = tempfile::tempdir().unwrap();
        let mut cfg = StoreConfig::new(td.path());
        cfg.max_item_size = 4;
        let s = Store::open(cfg).unwrap();
        let f = td.path().join("big.bin");
        std::fs::write(&f, b"too big for the limit").unwrap();
        let r = s.publish_path(&f, PublishAttrs::default()).await;
        assert!(matches!(r, Err(StoreError::TooLarge { .. })));
        assert_eq!(s.len(), 0);
    }

    /// The invariant: bytes that do not hash to the requested sha256 never become addressable.
    #[tokio::test]
    async fn ingest_rejects_wrong_content() {
        let td = tempfile::tempdir().unwrap();
        let s = store(td.path());
        let want = sha256_hex(b"the real content");
        for target in [Target::Cache, Target::Item(PublishAttrs::default())] {
            let mut ing = Ingest::begin(s.clone(), &want, target).await.unwrap();
            ing.write(b"forged content!").await.unwrap();
            let r = ing.finish().await;
            assert!(matches!(r, Err(StoreError::HashMismatch { .. })));
            assert!(matches!(s.lookup(&want), Lookup::Absent));
            assert!(!s.contains(&want));
        }
        assert_eq!(
            std::fs::read_dir(td.path().join("cache")).unwrap().count(),
            0
        );
        assert_eq!(
            std::fs::read_dir(td.path().join("items")).unwrap().count(),
            0
        );
        assert_eq!(std::fs::read_dir(td.path().join("tmp")).unwrap().count(), 0);
        // and the right content is accepted
        let mut ing = Ingest::begin(s.clone(), &want, Target::Cache)
            .await
            .unwrap();
        ing.write(b"the real content").await.unwrap();
        ing.finish().await.unwrap();
        assert!(matches!(s.lookup(&want), Lookup::Found(_)));
    }

    #[tokio::test]
    async fn dropped_ingest_leaves_nothing_and_partial_resumes() {
        let td = tempfile::tempdir().unwrap();
        let s = store(td.path());
        let data = b"0123456789abcdef";
        let want = sha256_hex(data);
        {
            let mut ing = Ingest::begin(s.clone(), &want, Target::Cache)
                .await
                .unwrap();
            ing.write(&data[..6]).await.unwrap();
            // dropped without finish
        }
        assert!(matches!(s.lookup(&want), Lookup::Absent));
        assert_eq!(std::fs::read_dir(td.path().join("tmp")).unwrap().count(), 0);
        {
            let mut ing = Ingest::begin(s.clone(), &want, Target::Cache)
                .await
                .unwrap();
            ing.write(&data[..6]).await.unwrap();
            ing.keep_partial();
        }
        let mut ing = Ingest::begin(s.clone(), &want, Target::Cache)
            .await
            .unwrap();
        assert_eq!(ing.offset(), 6);
        ing.write(&data[6..]).await.unwrap();
        ing.finish().await.unwrap();
        assert!(matches!(s.lookup(&want), Lookup::Found(_)));
    }

    #[tokio::test]
    async fn cache_lru_eviction() {
        let td = tempfile::tempdir().unwrap();
        let mut cfg = StoreConfig::new(td.path());
        cfg.cache_max = 25;
        let s = Store::open(cfg).unwrap();
        let mut hashes = vec![];
        for i in 0..3u8 {
            let data = vec![i; 10];
            let h = sha256_hex(&data);
            let mut ing = Ingest::begin(s.clone(), &h, Target::Cache).await.unwrap();
            ing.write(&data).await.unwrap();
            ing.finish().await.unwrap();
            // make "last used" strictly ordered
            {
                let mut g = s.inner.lock().unwrap();
                if let Some(Entry::Cache { last_used, .. }) = g.index.get_mut(&h) {
                    *last_used = 1000 + i as i64;
                }
            }
            hashes.push(h);
        }
        // third insert pushed total to 30 > 25: the oldest entry is gone
        assert!(matches!(s.lookup(&hashes[0]), Lookup::Absent));
        assert!(matches!(s.lookup(&hashes[1]), Lookup::Found(_)));
        assert!(matches!(s.lookup(&hashes[2]), Lookup::Found(_)));
        assert!(s.cache_bytes() <= 25);
    }

    #[tokio::test]
    async fn static_flat_and_oci_blobs() {
        let td = tempfile::tempdir().unwrap();
        let s = store(td.path().join("state").as_path());
        let flat = td.path().join("flat");
        std::fs::create_dir_all(flat.join("sub")).unwrap();
        std::fs::write(flat.join("one.bin"), b"flat one").unwrap();
        std::fs::write(flat.join("sub/two.bin"), b"flat two").unwrap();
        let oci = td.path().join("oci");
        std::fs::create_dir_all(&oci).unwrap();
        let good = sha256_hex(b"layer bytes");
        std::fs::write(oci.join(&good), b"layer bytes").unwrap();
        let liar = sha256_hex(b"claimed");
        std::fs::write(oci.join(&liar), b"but different").unwrap();
        std::fs::write(oci.join("not-a-digest"), b"x").unwrap();
        s.set_static_dirs(vec![(flat, Layout::Flat), (oci, Layout::OciBlobs)]);
        let s2 = s.clone();
        tokio::task::spawn_blocking(move || s2.rescan_static())
            .await
            .unwrap();
        assert_eq!(s.len(), 4);
        assert!(s.has_shareable_prefix(&sha256_hex(b"flat one")[..60]));
        assert!(matches!(
            s.lookup_verified(&sha256_hex(b"flat two")).await,
            Lookup::Found(_)
        ));
        assert!(matches!(s.lookup_verified(&good).await, Lookup::Found(_)));
        // the file whose content does not match its name is never served
        assert!(matches!(s.lookup_verified(&liar).await, Lookup::Absent));
        assert!(!s.contains(&liar));
        assert!(td.path().join("state/checksums.json").exists());
    }

    #[test]
    fn filename_sanitising() {
        assert_eq!(sanitize_filename("../../etc/passwd", "h"), "passwd");
        assert_eq!(sanitize_filename("", "h"), "h");
        assert_eq!(sanitize_filename("a\"b.txt", "h"), "ab.txt");
    }
}
