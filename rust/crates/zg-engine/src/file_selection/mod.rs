//! Engine-owned file matching and filesystem selection policy.

use std::borrow::Cow;
use std::path::{Path, PathBuf};

use ripgrep::ignore;

mod matcher;
mod policy;

pub(crate) use matcher::GlobMatcher;
pub(crate) use policy::ScanPolicy;

#[cfg(test)]
mod tests;

/// Compare text in NFC so macOS file names stored decomposed (NFD, e.g.
/// accented letters or Korean Hangul) still match the composed spelling
/// users type in `.gitignore` and `-g` globs. Other platforms keep byte-exact comparison.
pub(crate) fn compose(text: &str) -> Cow<'_, str> {
    #[cfg(target_os = "macos")]
    {
        use unicode_normalization::UnicodeNormalization;
        if !text.is_ascii() {
            let composed = text.nfc().collect::<String>();
            if composed != text {
                return Cow::Owned(composed);
            }
        }
    }
    Cow::Borrowed(text)
}

/// Apply [`compose`] to a path, keeping non-UTF-8 paths untouched.
pub(crate) fn compose_path(path: &Path) -> Cow<'_, Path> {
    match path.to_str().map(compose) {
        Some(Cow::Owned(composed)) => Cow::Owned(PathBuf::from(composed)),
        _ => Cow::Borrowed(path),
    }
}

/// Use the same catalog as the embedded ripgrep backend, not extractor names.
pub(crate) fn file_types(
    included: &[String],
    excluded: &[String],
) -> crate::EngineResult<ignore::types::Types> {
    let mut builder = ignore::types::TypesBuilder::new();
    builder.add_defaults();
    for name in included {
        builder.select(name);
    }
    for name in excluded {
        builder.negate(name);
    }
    builder
        .build()
        .map_err(|error| crate::EngineError::invalid_argument(error.to_string()))
}
