//! The r4 SDK contains llama and ggml, but no mtmd. Compile only its RGB
//! inference library at the same revision. No codecs, video helpers or CLI.
use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Path, PathBuf},
    process::Command,
};

use flate2::read::GzDecoder;
use sha2::{Digest, Sha256};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

// Match llama-cpp-sys-2/build_support/source-lock.json.
const REVISION: &str = "cd959bae99ff4bed22bef2604f45241c09bbb8c8";
const ARCHIVE_SHA256: &str = "fbe74146a3cdc00f706773eb233bc4aedb7d8c3c7e2122440e492a99c1ec5a76";
const TREE_SHA256: &str = "ce02e0f5a7c5d0590622bbecdf25a14bd518fb15f6e30a3dcef299ad79497329";

fn main() -> Result<()> {
    for name in [
        "LLAMA_CPP_SOURCE_DIR",
        "LLAMA_CPP_SOURCE_ARCHIVE",
        "LLAMA_CPP_SOURCE_CACHE",
        "LLAMA_CPP_OFFLINE",
        "CARGO_NET_OFFLINE",
        "CARGO_HOME",
        "HOME",
        "USERPROFILE",
    ] {
        println!("cargo:rerun-if-env-changed={name}");
    }
    println!("cargo:rerun-if-changed=src/vision.cpp");
    let root = sources()?;
    let mtmd = root.join("tools/mtmd");
    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++17")
        .warnings(false)
        .debug(false)
        .include(root.join("include"))
        .include(root.join("ggml/include"))
        .include(&mtmd)
        .file("src/vision.cpp");
    if build.get_compiler().is_like_msvc() {
        build.flag("/EHsc").flag("/utf-8");
    }
    for file in ["clip.cpp", "mtmd.cpp", "mtmd-audio.cpp", "mtmd-image.cpp"] {
        build.file(mtmd.join(file));
    }
    let mut models = Vec::new();
    for item in fs::read_dir(mtmd.join("models"))? {
        let path = item?.path();
        if path.extension().is_some_and(|ext| ext == "cpp") {
            models.push(path);
        }
    }
    models.sort();
    build.files(models).compile("zg_vision");
    Ok(())
}

fn sources() -> Result<PathBuf> {
    if let Some(source) = env::var_os("DEP_LLAMA_SOURCE_DIR") {
        assert_eq!(env::var("DEP_LLAMA_SOURCE_REVISION")?, REVISION);
        return Ok(source.into());
    }
    let manifest = fs::read(env::var("DEP_LLAMA_RUNTIME_MANIFEST")?)?;
    let sdk: serde_json::Value = serde_json::from_slice(&manifest)?;
    assert_eq!(sdk["llama_cpp_revision"], REVISION);

    if let Some(source) = env::var_os("LLAMA_CPP_SOURCE_DIR").map(PathBuf::from) {
        println!("cargo:rerun-if-changed={}", source.display());
        return Ok(source);
    }
    if let Some(path) = env::var_os("LLAMA_CPP_SOURCE_ARCHIVE") {
        return extract(Path::new(&path));
    }
    cached_sources()
}

fn extract(archive: &Path) -> Result<PathBuf> {
    println!("cargo:rerun-if-changed={}", archive.display());
    let file = verified(archive)?;
    let out = PathBuf::from(env::var("OUT_DIR")?);
    let prefix = format!("llama.cpp-{REVISION}");
    for entry in tar::Archive::new(GzDecoder::new(file)).entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path()?;
        let name = path.strip_prefix(&prefix)?;
        if [
            "include",
            "ggml/include",
            "src/llama-ext.h",
            "src/llama-arch.h",
            "tools/mtmd",
        ]
        .iter()
        .any(|part| name.starts_with(part))
        {
            entry.unpack_in(&out)?;
        }
    }
    Ok(out.join(prefix))
}

fn source_cache() -> Result<PathBuf> {
    if let Some(path) = env::var_os("LLAMA_CPP_SOURCE_CACHE") {
        return Ok(path.into());
    }
    let home = env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("HOME")
                .or_else(|| env::var_os("USERPROFILE"))
                .map(|home| PathBuf::from(home).join(".cargo"))
        })
        .ok_or("Cannot locate Cargo home; set LLAMA_CPP_SOURCE_CACHE")?;
    Ok(home.join("llama-cpp-sources"))
}

fn cached_sources() -> Result<PathBuf> {
    let cache = source_cache()?.join(ARCHIVE_SHA256);
    let archive = cache.join("mtmd.tar.gz");
    let tree = cache.join("source");
    let cached = || -> io::Result<bool> { Ok(archive.try_exists()? || tree.try_exists()?) };
    if !cached()? {
        if ["LLAMA_CPP_OFFLINE", "CARGO_NET_OFFLINE"]
            .iter()
            .any(|name| {
                env::var(name).is_ok_and(|value| {
                    matches!(
                        value.to_ascii_uppercase().as_str(),
                        "1" | "TRUE" | "ON" | "YES"
                    )
                })
            })
        {
            return Err(
                "Offline build needs cached llama.cpp sources or LLAMA_CPP_SOURCE_ARCHIVE".into(),
            );
        }
        fs::create_dir_all(&cache)?;
        // Share the writer lock with llama-cpp-sys-2. Published entries are immutable.
        let lock = fs::File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(cache.join(".lock"))?;
        lock.lock()?;
        if !cached()? {
            download(&cache, &archive)?;
        }
    }
    if archive.try_exists()? {
        return extract(&archive);
    }
    println!("cargo:rerun-if-changed={}", tree.display());
    verify_tree(&tree)?;
    Ok(tree)
}

fn download(cache: &Path, archive: &Path) -> Result<()> {
    let temp = tempfile::NamedTempFile::new_in(cache)?;
    let url = format!("https://codeload.github.com/ggml-org/llama.cpp/tar.gz/{REVISION}");
    let status = Command::new("curl")
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--connect-timeout",
            "15",
            "--max-time",
            "1200",
            "--retry",
            "3",
            "-o",
        ])
        .arg(temp.path())
        .arg(url)
        .status()?;
    if !status.success() {
        return Err("Unable to download pinned llama.cpp sources".into());
    }
    verified(temp.path())?;
    temp.persist(archive)?;
    Ok(())
}

// Match llama-cpp-sys-2's tree digest: sorted length-prefixed portable paths
// followed by the lowercase hex digest of each regular file.
fn verify_tree(root: &Path) -> Result<()> {
    if !fs::symlink_metadata(root)?.is_dir() || root.join(".git").try_exists()? {
        return Err("Invalid cached llama.cpp source directory".into());
    }
    let mut directories = vec![root.to_owned()];
    let mut files = BTreeMap::new();
    let mut bytes = 0u64;
    while let Some(dir) = directories.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                directories.push(path);
                continue;
            }
            if !kind.is_file() {
                return Err("Non-regular file in cached llama.cpp sources".into());
            }
            bytes = bytes.saturating_add(entry.metadata()?.len());
            if bytes > 1024 * 1024 * 1024 || files.len() >= 50_000 {
                return Err("Cached llama.cpp source tree exceeds verification limits".into());
            }
            let name = path
                .strip_prefix(root)?
                .to_str()
                .ok_or("Invalid cached source path")?
                .replace(std::path::MAIN_SEPARATOR, "/");
            files.insert(name, sha256(&mut fs::File::open(path)?)?);
        }
    }
    let mut hash = Sha256::new();
    for (name, digest) in files {
        hash.update((name.len() as u64).to_be_bytes());
        hash.update(name.as_bytes());
        hash.update(digest.as_bytes());
    }
    if format!("{:x}", hash.finalize()) != TREE_SHA256 {
        return Err("Cached llama.cpp source tree SHA-256 mismatch".into());
    }
    Ok(())
}

fn sha256(file: &mut fs::File) -> Result<String> {
    let mut hash = Sha256::new();
    io::copy(file, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

fn verified(path: &Path) -> Result<fs::File> {
    use io::Seek;
    let mut file = fs::File::open(path)?;
    if sha256(&mut file)? != ARCHIVE_SHA256 {
        return Err("llama.cpp source archive SHA-256 mismatch".into());
    }
    file.rewind()?;
    Ok(file)
}
