//! Conservative path priors over workspace-relative components.
use super::query::QueryFeatures;
use crate::{
    api::context::options::QueryFilter,
    domain::{FileCategory, FileFormat},
};

const MAX_GLOB_BRANCHES: usize = 32;

#[derive(Clone, Copy, Debug, Default)]
// These independent features may all apply at once.
#[allow(clippy::struct_excessive_bools)]
pub(super) struct Roles {
    pub(super) tests: bool,
    pub(super) dependency: bool,
    pub(super) example: bool,
    pub(super) generated: bool,
}

impl Roles {
    pub(super) fn from_path(path: &str) -> Self {
        let normalized = path.replace('\\', "/");
        let is_dir_only = normalized.ends_with('/');
        let orig_parts = normalized
            .split('/')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>();
        let (orig_directories, orig_file) = if is_dir_only {
            (orig_parts.as_slice(), "")
        } else {
            (
                orig_parts
                    .get(..orig_parts.len().saturating_sub(1))
                    .unwrap_or_default(),
                orig_parts.last().copied().unwrap_or_default(),
            )
        };
        let orig_stem = orig_file
            .rsplit_once('.')
            .map_or(orig_file, |(stem, _)| stem);
        let lower = normalized.to_lowercase();
        let parts = lower
            .split('/')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>();
        let (directories, file) = if is_dir_only {
            (parts.as_slice(), "")
        } else {
            (
                parts
                    .get(..parts.len().saturating_sub(1))
                    .unwrap_or_default(),
                parts.last().copied().unwrap_or_default(),
            )
        };
        let (stem, ext) = file.rsplit_once('.').unwrap_or((file, ""));
        let in_src_main = directories.windows(2).any(|w| w == ["src", "main"]);
        let is_storybook_file =
            is_js_ts_ext(ext) && (file.contains(".stories.") || file.contains(".story."));
        let camel_test_file = orig_stem.ends_with("Test")
            || orig_stem.ends_with("Tests")
            || orig_stem.ends_with("TestSuite")
            || (orig_stem.starts_with("Test")
                && orig_stem
                    .as_bytes()
                    .get(4)
                    .is_some_and(u8::is_ascii_uppercase));
        let test_dir = directories.iter().any(|s| is_test_directory(s))
            || orig_directories
                .iter()
                .any(|s| s.len() > 5 && s.ends_with("Tests"));
        let test_file = !is_storybook_file
            && (file.contains(".test.")
                || (file.contains(".spec.") && is_code_file_name(orig_file, file))
                || stem.ends_with("_test")
                || stem.ends_with("_tests")
                || file.starts_with("test_")
                || stem == "test"
                || (!in_src_main && camel_test_file)
                || is_language_scoped_test_file(file, stem, orig_stem, ext, in_src_main));
        Self {
            tests: test_dir || test_file,
            dependency: directories.iter().any(|s| {
                matches!(
                    *s,
                    "vendor" | "thirdparty" | "third_party" | "third-party" | "node_modules"
                )
            }),
            example: directories.iter().any(|s| {
                matches!(
                    *s,
                    "example" | "examples" | "fixtures" | "__fixtures__" | "mocks" | "__mocks__"
                )
            }),
            // Do not infer generated code from dist/, build/, or .d.ts alone.
            generated: file.contains(".generated.")
                || file.ends_with(".pb.go")
                || file.ends_with(".g.cs"),
        }
    }

    fn from_glob(pattern: &str) -> Self {
        let branches = expand_glob_branches(pattern);
        let mut iter = branches.iter().map(|branch| Self::from_path(branch));
        let Some(first) = iter.next() else {
            return Self::default();
        };
        iter.fold(first, |acc, role| Self {
            tests: acc.tests && role.tests,
            dependency: acc.dependency && role.dependency,
            example: acc.example && role.example,
            generated: acc.generated && role.generated,
        })
    }

    pub(super) fn overrides(query: &QueryFeatures, filter: &QueryFilter) -> Self {
        let included = filter
            .globs
            .iter()
            .filter(|r| !r.pattern.starts_with('!'))
            .map(|r| Self::from_glob(&r.pattern))
            .collect::<Vec<_>>();
        let explicit = query
            .paths
            .iter()
            .map(|path| Self::from_path(path))
            .collect::<Vec<_>>();
        Self {
            tests: explicit.iter().any(|r| r.tests)
                || query.tests
                || (!included.is_empty() && included.iter().all(|r| r.tests)),
            dependency: explicit.iter().any(|r| r.dependency)
                || query.dependencies
                || (!included.is_empty() && included.iter().all(|r| r.dependency)),
            example: explicit.iter().any(|r| r.example)
                || query.examples
                || (!included.is_empty() && included.iter().all(|r| r.example)),
            generated: explicit.iter().any(|r| r.generated)
                || query.generated
                || (!included.is_empty() && included.iter().all(|r| r.generated)),
        }
    }

    pub(super) fn factor(self, overrides: Self) -> f64 {
        [
            (self.tests && !overrides.tests, 0.55_f64),
            (self.dependency && !overrides.dependency, 0.60),
            (self.example && !overrides.example, 0.75),
            (self.generated && !overrides.generated, 0.55),
        ]
        .into_iter()
        .filter(|(active, _)| *active)
        .map(|(_, factor)| factor)
        .fold(1.0, f64::min)
    }

    pub(super) fn names(self) -> Vec<String> {
        [
            (self.tests, "test"),
            (self.dependency, "dependency"),
            (self.example, "example"),
            (self.generated, "generated"),
        ]
        .into_iter()
        .filter(|(active, _)| *active)
        .map(|(_, name)| name.to_owned())
        .collect()
    }
}

fn is_js_ts_ext(ext: &str) -> bool {
    matches!(
        ext,
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts"
    )
}

fn is_code_file_name(orig_file: &str, lower_file: &str) -> bool {
    let is_code = |name: &str| {
        FileFormat::from_file_name(name.as_ref())
            .iter()
            .any(|format| format.categories() == [FileCategory::Code])
    };
    is_code(orig_file) || is_code(lower_file)
}

fn is_test_directory(dir: &str) -> bool {
    matches!(
        dir,
        "test"
            | "tests"
            | "__tests__"
            | "spec"
            | "specs"
            | "testcases"
            | "test_cases"
            | "test-cases"
            | "unittest"
            | "unittests"
            | "e2e"
            | "__e2e__"
            | "__snapshots__"
            | "fuzz_targets"
            | "testutil"
            | "testutils"
            | "test_util"
            | "test_utils"
            | "test-util"
            | "test-utils"
            | "testhelper"
            | "testhelpers"
            | "test_helper"
            | "test_helpers"
            | "test-helper"
            | "test-helpers"
            | "testdata"
            | "test_data"
            | "test-data"
    ) || dir.ends_with("_test")
        || dir.ends_with("_tests")
        || dir.ends_with("-test")
        || dir.ends_with("-tests")
        || dir.rsplit_once('.').is_some_and(|(_, ext)| {
            matches!(
                ext,
                "test" | "tests" | "unittests" | "integrationtests" | "functionaltests"
            )
        })
}

fn is_jvm_test_stem(orig_stem: &str) -> bool {
    orig_stem
        .strip_suffix("IT")
        .and_then(|prefix| prefix.chars().next_back())
        .is_some_and(char::is_lowercase)
        || orig_stem.ends_with("ITCase")
        || orig_stem.ends_with("TestCase")
}

// Scope language-specific conventions (`-spec.`/`*Spec`/`*IT`/`*_unittest`/etc.)
// by extension to avoid penalizing production types or docs such as PodSpec.go
// or openapi-spec.yaml.
fn is_language_scoped_test_file(
    file: &str,
    stem: &str,
    orig_stem: &str,
    ext: &str,
    in_src_main: bool,
) -> bool {
    match ext {
        ext if is_js_ts_ext(ext) => {
            stem.ends_with("-test")
                || file.contains("-test.")
                || stem.ends_with("-spec")
                || file.contains("-spec.")
                || file.contains(".cy.")
                || file.contains(".e2e.")
        }
        "c" | "cc" | "cpp" | "cxx" | "m" | "mm" | "h" | "hpp" => {
            stem.ends_with("_unittest")
                || stem.ends_with("_unittests")
                || stem.ends_with("_browsertest")
                || stem.ends_with("_apitest")
                || stem.ends_with("_pixeltest")
                || stem.ends_with("-test")
                || file.contains("-test.")
                || file.starts_with("gtest_")
        }
        "java" | "kt" => !in_src_main && is_jvm_test_stem(orig_stem),
        "groovy" => {
            !in_src_main
                && ((orig_stem.len() > 4 && orig_stem.ends_with("Spec"))
                    || is_jvm_test_stem(orig_stem))
        }
        "scala" => !in_src_main && orig_stem.len() > 4 && orig_stem.ends_with("Spec"),
        "rb" => stem.ends_with("_spec"),
        "py" => {
            file == "conftest.py"
                || stem.ends_with("_unittest")
                || stem.ends_with("_pytest")
                || file.starts_with("pytest_")
        }
        "php" => orig_stem.len() > 4 && orig_stem.ends_with("Cest"),
        "erl" => orig_stem.len() > 6 && orig_stem.ends_with("_SUITE"),
        _ => false,
    }
}

fn expand_glob_branches(pattern: &str) -> Vec<String> {
    let mut current = vec![pattern.to_owned()];
    loop {
        let mut changed = false;
        let mut next = Vec::new();
        for item in &current {
            let expanded = expand_first_brace(item).or_else(|| expand_first_char_class(item));
            if let Some(branches) = expanded {
                if next.len() + branches.len() > MAX_GLOB_BRANCHES {
                    return vec![pattern.to_owned()];
                }
                next.extend(branches);
                changed = true;
            } else {
                next.push(item.clone());
            }
        }
        if !changed {
            return current;
        }
        current = next;
    }
}

fn expand_first_brace(pattern: &str) -> Option<Vec<String>> {
    let bytes = pattern.as_bytes();
    let mut open = None;
    let mut depth = 0_usize;
    let mut splits = Vec::new();
    let mut close = None;
    for (idx, &b) in bytes.iter().enumerate() {
        match b {
            b'{' => {
                if depth == 0 {
                    open = Some(idx);
                    splits.clear();
                }
                depth += 1;
            }
            b',' if depth == 1 => splits.push(idx),
            b'}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    close = Some(idx);
                    break;
                }
            }
            _ => {}
        }
    }
    let (open, close) = (open?, close?);
    let prefix = &pattern[..open];
    let suffix = &pattern[close + 1..];
    let mut results = Vec::new();
    let mut start = open + 1;
    for split in splits {
        results.push(format!("{prefix}{}{suffix}", &pattern[start..split]));
        start = split + 1;
    }
    results.push(format!("{prefix}{}{suffix}", &pattern[start..close]));
    Some(results)
}

fn expand_first_char_class(pattern: &str) -> Option<Vec<String>> {
    let mut offset = 0;
    while let Some(rel_open) = pattern[offset..].find('[') {
        let open = offset + rel_open;
        let rest = &pattern[open + 1..];
        let rel_close = rest.find(']')?;
        let close = open + 1 + rel_close;
        let body = &pattern[open + 1..close];
        if body.is_empty() || body.starts_with(['!', '^']) || body.contains("[:") {
            offset = close + 1;
            continue;
        }
        let chars: Vec<char> = body.chars().collect();
        let mut expanded_chars = Vec::new();
        let mut i = 0;
        while i < chars.len() {
            if i + 2 < chars.len() && chars[i + 1] == '-' {
                let start = chars[i];
                let end = chars[i + 2];
                if start <= end {
                    let count = u32::from(end) - u32::from(start) + 1;
                    if expanded_chars.len()
                        + usize::try_from(count).unwrap_or(MAX_GLOB_BRANCHES + 1)
                        > MAX_GLOB_BRANCHES
                    {
                        return Some(vec![String::new(); MAX_GLOB_BRANCHES + 1]);
                    }
                    expanded_chars.extend(start..=end);
                } else {
                    return None;
                }
                i += 3;
            } else {
                expanded_chars.push(chars[i]);
                i += 1;
            }
        }
        if expanded_chars.is_empty() {
            return None;
        }
        let prefix = &pattern[..open];
        let suffix = &pattern[close + 1..];
        return Some(
            expanded_chars
                .into_iter()
                .map(|ch| format!("{prefix}{ch}{suffix}"))
                .collect(),
        );
    }
    None
}
