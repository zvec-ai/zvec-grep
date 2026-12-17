//! One immutable blob table per Git tree, with content-addressed packs shared
//! across tables. The catalog is the only mutable pointer to published data.

use std::{
    collections::{HashMap, HashSet},
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
};

use gix::ObjectId;
use serde::{Deserialize, Serialize};

use super::{PACK_BYTES, Span, storage_error};
use crate::{
    EngineResult,
    utils::{atomic_write, file_exists, reject_symlink, sha256_hex, sha256_hex_parts},
};

const MAX_TREES: usize = 3;
// Reject damaged or sparse metadata before allocating for its apparent size.
const MAX_CATALOG_BYTES: usize = 4 * 1024 * 1024;
const MAX_TABLE_BYTES: usize = 128 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
pub(super) struct Snapshot {
    pub tree: String,
    table: String,
    pub packs: Vec<String>,
}

fn valid_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(super) fn directory(root: &Path, home: Option<&Path>) -> EngineResult<PathBuf> {
    let home = match home
        .map(Path::to_owned)
        .or_else(|| std::env::var_os("ZVEC_GREP_HOME").map(PathBuf::from))
    {
        Some(path) if !path.as_os_str().is_empty() => path,
        Some(_) => return Err(storage_error("empty home directory")),
        None => crate::config::global_config_path()?
            .parent()
            .expect("config has parent")
            .to_owned(),
    };
    let root = root.canonicalize().map_err(storage_error)?;
    let mut dir = home;
    for part in [
        "rg-index",
        "v2",
        &sha256_hex(root.as_os_str().as_encoded_bytes()),
    ] {
        dir.push(part);
        reject_symlink(&dir)?;
    }
    Ok(dir)
}

pub(super) fn writer(dir: &Path) -> EngineResult<File> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.recursive(true).create(dir).map_err(storage_error)?;
    let path = dir.join("lock");
    file_exists(&path)?;
    let file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
        .map_err(storage_error)?;
    file.lock().map_err(storage_error)?;
    Ok(file)
}

pub(super) fn reader(dir: &Path) -> EngineResult<Option<File>> {
    let path = dir.join("lock");
    if !file_exists(&path)? {
        return Ok(None);
    }
    let file = File::open(path).map_err(storage_error)?;
    // Never queue a search behind an index build.
    Ok(file.try_lock_shared().ok().map(|()| file))
}

fn check_size(len: usize, limit: usize) -> EngineResult<()> {
    if len > limit {
        return Err(storage_error("index object too large"));
    }
    Ok(())
}

fn read(dir: &Path, name: &str, limit: usize) -> EngineResult<Vec<u8>> {
    let path = dir.join(name);
    if !file_exists(&path)? {
        return Err(storage_error("missing object"));
    }
    let mut file = File::open(path).map_err(storage_error)?;
    let len =
        usize::try_from(file.metadata().map_err(storage_error)?.len()).map_err(storage_error)?;
    check_size(len, limit)?;
    let mut data = vec![0; len];
    file.read_exact(&mut data).map_err(storage_error)?;
    Ok(data)
}

pub(super) fn catalog(dir: &Path) -> EngineResult<Vec<Snapshot>> {
    if !file_exists(&dir.join("catalog"))? {
        return Ok(Vec::new());
    }
    let entries: Vec<Snapshot> =
        serde_json::from_slice(&read(dir, "catalog", MAX_CATALOG_BYTES)?).map_err(storage_error)?;
    if entries.len() > MAX_TREES
        || entries.iter().any(|s| {
            ObjectId::from_hex(s.tree.as_bytes()).is_err()
                || !valid_id(&s.table)
                || s.packs.iter().any(|p| !valid_id(p))
        })
    {
        return Err(storage_error("invalid catalog"));
    }
    Ok(entries)
}

pub(super) fn publish(dir: &Path, mut entries: Vec<Snapshot>) -> EngineResult<usize> {
    entries.truncate(MAX_TREES);
    let path = dir.join("catalog");
    if entries.is_empty() {
        // Dropping the index should work even when the disk is full.
        if file_exists(&path)? {
            fs::remove_file(path).map_err(storage_error)?;
        }
    } else {
        let catalog = serde_json::to_vec(&entries).map_err(storage_error)?;
        check_size(catalog.len(), MAX_CATALOG_BYTES)?;
        atomic_write(&path, &catalog)?;
    }
    // Only after the new catalog is durable can unreferenced objects be retired.
    let keep: HashSet<_> = entries
        .iter()
        .flat_map(|s| std::iter::once(&s.table).chain(&s.packs))
        .map(String::as_str)
        .collect();
    for entry in fs::read_dir(dir).map_err(storage_error)? {
        let entry = entry.map_err(storage_error)?;
        if let Some(id) = entry.file_name().to_str()
            && ((valid_id(id) && !keep.contains(id)) || id.starts_with(".atomic-"))
            && entry.file_type().map_err(storage_error)?.is_file()
        {
            fs::remove_file(entry.path()).map_err(storage_error)?;
        }
    }
    Ok(entries.len())
}

pub(super) fn write_pack(dir: &Path, data: &[u8]) -> EngineResult<String> {
    let id = sha256_hex(data);
    atomic_write(&dir.join(&id), data)?;
    Ok(id)
}

pub(super) fn read_pack(dir: &Path, id: &str) -> EngineResult<Vec<u8>> {
    let data = read(dir, id, PACK_BYTES)?;
    if sha256_hex(&data) != id {
        return Err(storage_error("corrupt pack"));
    }
    Ok(data)
}

// Bind the ordinal-to-pack mapping to the table checksum. All digests have a
// fixed width, and the count separates the pack list from the records.
fn table_id(tree: &str, packs: &[String], data: &[u8]) -> String {
    sha256_hex_parts(
        [tree.as_bytes(), &(packs.len() as u64).to_le_bytes()]
            .into_iter()
            .chain(packs.iter().map(String::as_bytes))
            .chain([data]),
    )
}

impl Snapshot {
    pub(super) fn save(
        dir: &Path,
        tree: String,
        packs: Vec<String>,
        records: &[u8],
    ) -> EngineResult<Self> {
        check_size(records.len(), MAX_TABLE_BYTES)?;
        let table = table_id(&tree, &packs, records);
        atomic_write(&dir.join(&table), records)?;
        Ok(Self { tree, table, packs })
    }

    pub(super) fn open(&self, dir: &Path) -> EngineResult<HashMap<ObjectId, Span>> {
        let bytes = read(dir, &self.table, MAX_TABLE_BYTES)?;
        if table_id(&self.tree, &self.packs, &bytes) != self.table {
            return Err(storage_error("corrupt table"));
        }
        // Records contain a raw SHA-1/SHA-256 ID and three little-endian u32s.
        let width = self.tree.len() / 2;
        let mut rows = bytes.chunks_exact(width + 12);
        if !rows.remainder().is_empty() {
            return Err(storage_error("incomplete record"));
        }
        let mut lookup = HashMap::with_capacity(rows.len());
        for row in &mut rows {
            let (id, fields) = row.split_at(width);
            let number = |n: usize| {
                u32::from_le_bytes(fields[n..n + 4].try_into().expect("fixed width")) as usize
            };
            let span = Span {
                pack: number(0),
                start: number(4),
                len: number(8),
            };
            if span.pack >= self.packs.len() {
                return Err(storage_error("invalid pack ordinal"));
            }
            lookup.insert(ObjectId::try_from(id).map_err(storage_error)?, span);
        }
        Ok(lookup)
    }
}
