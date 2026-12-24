//! Conservative path priors over workspace-relative components.
use super::query::QueryFeatures;
use crate::api::context::options::QueryFilter;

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
        let orig_parts = normalized
            .split('/')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>();
        let orig_file = orig_parts.last().copied().unwrap_or_default();
        let orig_stem = orig_file
            .rsplit_once('.')
            .map_or(orig_file, |(stem, _)| stem);
        let orig_directories = orig_parts
            .get(..orig_parts.len().saturating_sub(1))
            .unwrap_or_default();
        let lower = normalized.to_lowercase();
        let parts = lower
            .split('/')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>();
        let file = parts.last().copied().unwrap_or_default();
        let directories = parts
            .get(..parts.len().saturating_sub(1))
            .unwrap_or_default();
        let (stem, ext) = file.rsplit_once('.').unwrap_or((file, ""));
        let camel_test_file = orig_stem.ends_with("Test")
            || orig_stem.ends_with("Tests")
            || orig_stem.ends_with("TestSuite")
            || (orig_stem.starts_with("Test")
                && orig_stem
                    .as_bytes()
                    .get(4)
                    .is_some_and(u8::is_ascii_uppercase));
        Self {
            tests: directories.iter().any(|s| is_test_directory(s))
                || orig_directories
                    .iter()
                    .any(|s| s.len() > 5 && s.ends_with("Tests"))
                || file.contains(".test.")
                || file.ends_with(".t.sol")
                || stem.ends_with("_test")
                || stem.ends_with("_tests")
                || file.starts_with("test_")
                || stem == "test"
                || camel_test_file
                || is_language_scoped_test_file(file, stem, orig_stem, ext),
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

    pub(super) fn overrides(query: &QueryFeatures, filter: &QueryFilter) -> Self {
        let included = filter
            .globs
            .iter()
            .filter(|r| !r.pattern.starts_with('!'))
            .map(|r| Self::from_path(&r.pattern))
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
            | "jest"
            | "vitest"
            | "cypress"
            | "playwright"
            | "fuzz"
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

// Scope language-specific conventions (including `.spec.`/`-spec.`/`*Spec`) by
// extension to avoid penalizing production types or docs such as PodSpec.go,
// openapi.spec.yaml, or openapi-spec.yaml.
fn is_language_scoped_test_file(file: &str, stem: &str, orig_stem: &str, ext: &str) -> bool {
    match ext {
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => {
            stem.ends_with("-test")
                || file.contains("-test.")
                || stem.ends_with("-spec")
                || file.contains("-spec.")
                || file.contains(".spec.")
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
        "java" | "kt" => is_jvm_test_stem(orig_stem),
        "groovy" => {
            (orig_stem.len() > 4 && orig_stem.ends_with("Spec")) || is_jvm_test_stem(orig_stem)
        }
        "scala" => orig_stem.len() > 4 && orig_stem.ends_with("Spec"),
        "rb" => stem.ends_with("_spec"),
        "py" => {
            file == "conftest.py"
                || stem.ends_with("_unittest")
                || stem.ends_with("_pytest")
                || file.starts_with("pytest_")
        }
        "php" => orig_stem.len() > 4 && orig_stem.ends_with("Cest"),
        "phpt" | "bats" => true,
        "erl" => orig_stem.len() > 6 && orig_stem.ends_with("_SUITE"),
        _ => false,
    }
}
