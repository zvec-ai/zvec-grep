//! The r4 SDK contains llama and ggml, but no mtmd. Compile only its RGB
//! inference library at the same revision. No codecs, video helpers or CLI.
use std::{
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

fn main() -> Result<()> {
    for name in [
        "LLAMA_CPP_SOURCE_DIR",
        "LLAMA_CPP_SOURCE_ARCHIVE",
        "LLAMA_CPP_SOURCE_CACHE",
        "LLAMA_CPP_OFFLINE",
        "CARGO_NET_OFFLINE",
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
    let archive = if let Some(path) = env::var_os("LLAMA_CPP_SOURCE_ARCHIVE") {
        PathBuf::from(path)
    } else {
        cached_archive()?
    };
    println!("cargo:rerun-if-changed={}", archive.display());
    let file = verified(&archive)?;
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

fn cached_archive() -> Result<PathBuf> {
    let cache = env::var_os("LLAMA_CPP_SOURCE_CACHE")
        .map_or_else(
            || PathBuf::from(env!("CARGO_HOME")).join("llama-cpp-sources"),
            PathBuf::from,
        )
        .join(ARCHIVE_SHA256);
    let archive = cache.join("mtmd.tar.gz");
    if !archive.try_exists()? {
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
        let temp = tempfile::NamedTempFile::new_in(cache)?;
        let url = format!("https://codeload.github.com/ggml-org/llama.cpp/tar.gz/{REVISION}");
        let status = Command::new("curl")
            .args([
                "-fsSL",
                "--proto",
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
        temp.persist(&archive)?;
    }
    Ok(archive)
}

fn verified(path: &Path) -> Result<fs::File> {
    use io::Seek;
    let mut file = fs::File::open(path)?;
    let mut hash = Sha256::new();
    io::copy(&mut file, &mut hash)?;
    if format!("{:x}", hash.finalize()) != ARCHIVE_SHA256 {
        return Err("llama.cpp source archive SHA-256 mismatch".into());
    }
    file.rewind()?;
    Ok(file)
}
