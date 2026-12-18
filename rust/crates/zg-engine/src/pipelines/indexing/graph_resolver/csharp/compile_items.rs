//! Statically visible linked Compile items. Only match indexed relative paths.
//! Never run `MSBuild`, read environment properties or enumerate glob targets.
use std::collections::HashMap;
use std::path::Path;

use globset::{GlobBuilder, GlobMatcher};
use roxmltree::{Document, Node};

#[derive(Default)]
pub(super) struct Includes {
    patterns: Vec<GlobMatcher>,
    excluded_callers: Vec<GlobMatcher>,
}

impl Includes {
    pub(super) fn matches(&self, caller: &str, candidate: &str) -> bool {
        self.patterns.iter().any(|p| p.is_match(candidate))
            && !self.excluded_callers.iter().any(|p| p.is_match(caller))
    }

    pub(super) fn fingerprint(&self) -> (Vec<&str>, Vec<&str>) {
        let patterns = self.patterns.iter().map(|p| p.glob().glob()).collect();
        let exclusions = self
            .excluded_callers
            .iter()
            .map(|p| p.glob().glob())
            .collect();
        (patterns, exclusions)
    }
}

fn property_values(doc: &Document<'_>, directory: &str, values: &mut HashMap<String, String>) {
    for group in doc
        .root_element()
        .children()
        .filter(|n| n.has_tag_name("PropertyGroup"))
    {
        for item in group.children().filter(Node::is_element) {
            let name = item.tag_name().name();
            if group.attribute("Condition").is_some() || item.attribute("Condition").is_some() {
                values.remove(name);
            } else if let Some(text) = item.text() {
                if text.trim().starts_with(['/', '\\']) {
                    values.remove(name);
                    continue;
                }
                let path = text
                    .trim()
                    .replace("$(MSBuildThisFileDirectory)", directory);
                values.insert(name.to_owned(), path);
            }
        }
    }
}

// The nearest Directory.Build.props replaces its ancestors unless it explicitly
// imports the parent props. Read only the standard parent lookup, within root.
fn inherited_properties(root: &Path, dir: &Path, values: &mut HashMap<String, String>) {
    let mut files = Vec::new();
    for parent in dir.ancestors() {
        let props = root.join(parent).join("Directory.Build.props");
        if !props.is_file() {
            continue;
        }
        let Ok(path) = props.canonicalize() else {
            return;
        };
        if !path.starts_with(root) {
            return;
        }
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        let Ok(doc) = Document::parse(&text) else {
            return;
        };
        let inherits = doc.root_element().children().any(|n| n.has_tag_name("Import")
            && n.attribute("Condition").is_none()
            && n.attribute("Project").is_some_and(|s| s.replace('\\', "/").replace(' ', "")
                == "$([MSBuild]::GetDirectoryNameOfFileAbove($(MSBuildThisFileDirectory)../,Directory.Build.props))/Directory.Build.props"));
        files.push((super::projects::key(parent), text));
        if !inherits {
            break;
        }
    }
    for (parent, text) in files.into_iter().rev() {
        if let Ok(doc) = Document::parse(&text) {
            property_values(&doc, &format!("/{parent}/"), values);
        }
    }
}

fn pattern(directory: &str, input: &str, values: &HashMap<String, String>) -> Option<GlobMatcher> {
    let input = input.trim().replace('\\', "/");
    if input.starts_with('/') || input.contains([':', ';', '@', '%', '[', ']', '{', '}']) {
        return None;
    }
    let expanded = if let Some(rest) = input.strip_prefix("$(") {
        let (name, tail) = rest.split_once(')')?;
        format!("{}{tail}", values.get(name)?).replace('\\', "/")
    } else {
        input
    };
    if expanded.contains(['$', ';', ':', '@', '%', '[', ']', '{', '}']) {
        return None;
    }
    let full = if expanded.starts_with('/') {
        expanded
    } else {
        format!("{directory}/{expanded}")
    };
    let mut segments = Vec::new();
    for part in full.split('/') {
        match part {
            "" | "." => (),
            ".." => {
                segments.pop()?;
            }
            _ => segments.push(part),
        }
    }
    GlobBuilder::new(&segments.join("/"))
        .literal_separator(true)
        .build()
        .ok()
        .map(|g| g.compile_matcher())
}

pub(super) fn read(root: &Path, project: &str) -> Includes {
    let mut result = Includes::default();
    let Ok(root) = root.canonicalize() else {
        return result;
    };
    let Ok(path) = root.join(project).canonicalize() else {
        return result;
    };
    if !path.starts_with(&root) {
        return result;
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return result;
    };
    let Ok(doc) = Document::parse(&text) else {
        return result;
    };
    let groups = || {
        doc.root_element()
            .children()
            .filter(|n| n.has_tag_name("ItemGroup"))
    };
    if !groups().any(|g| {
        g.children()
            .any(|i| i.has_tag_name("Compile") && i.attribute("Include").is_some())
    }) {
        return result;
    }
    let dir = Path::new(project).parent().unwrap_or(Path::new(""));
    let directory = super::projects::key(dir);
    let mut values = HashMap::new();
    inherited_properties(&root, dir, &mut values);
    property_values(&doc, &format!("/{directory}/"), &mut values);
    values.insert(
        "MSBuildThisFileDirectory".to_owned(),
        format!("/{directory}/"),
    );
    // If the opposite branch removes every local source, the original caller
    // itself proves which group is active. Exclude any re-added stub files.
    let mut guards = Vec::new();
    for g in groups() {
        let Some(cond) = g.attribute("Condition") else {
            continue;
        };
        let Some((property, value)) = cond.split_once("==") else {
            continue;
        };
        if !property.trim().starts_with("'$(")
            || !property.trim().ends_with(")'")
            || !value.trim().eq_ignore_ascii_case("'true'")
        {
            continue;
        }
        if g.children().any(|i| {
            i.has_tag_name("Compile")
                && i.attribute("Condition").is_none()
                && i.attribute("Exclude").is_none()
                && i.attribute("Remove")
                    .is_some_and(|s| s.replace('\\', "/") == "**/*.cs")
        }) {
            guards.push(format!("{} != {}", property.trim(), value.trim()));
            for spec in g
                .children()
                .filter(|i| i.has_tag_name("Compile"))
                .filter_map(|i| i.attribute("Include"))
            {
                let Some(glob) = pattern(&directory, spec, &values) else {
                    return Includes::default();
                };
                result.excluded_callers.push(glob);
            }
        }
    }
    for group in groups() {
        let condition = group.attribute("Condition").unwrap_or("true").trim();
        // Only recognize the exact complementary spelling built above.
        // Different spacing or casing can leave a valid link unresolved.
        let active =
            condition.eq_ignore_ascii_case("true") || guards.iter().any(|s| s == condition);
        for item in group.children().filter(|i| i.has_tag_name("Compile")) {
            if let Some(remove) = item.attribute("Remove") {
                // Only local removal patterns cannot affect external links.
                if remove.contains(['$', '@', '%', ';', ':'])
                    || remove.contains("..")
                    || remove.starts_with(['/', '\\'])
                {
                    return Includes::default();
                }
                continue;
            }
            if !active
                || item.attribute("Condition").is_some()
                || item.attribute("Exclude").is_some()
            {
                continue;
            }
            if let Some(spec) = item.attribute("Include")
                && let Some(glob) = pattern(&directory, spec, &values)
            {
                result.patterns.push(glob);
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::read;
    use std::fs;

    #[test]
    fn linked_files_require_static_in_workspace_evidence() {
        let workspace = tempfile::tempdir().expect("workspace");
        let root = workspace.path();
        fs::create_dir_all(root.join("App")).expect("project directory");
        let project = "App/App.csproj";
        fs::write(
            root.join(project),
            r#"<Project><ItemGroup>
            <Compile Include="../Shared/**/*.cs" />
            <Compile Include="../Excluded/**/*.cs" Exclude="../Excluded/A.cs" />
            <Compile Include="../Conditional/**/*.cs" Condition="'$(Target)' == 'net9.0'" />
            <Compile Include="$(Unknown)/**/*.cs" />
            <Compile Include="../../Escape/**/*.cs" />
        </ItemGroup></Project>"#,
        )
        .expect("write project fixture");
        let items = read(root, project);
        assert!(items.matches("App/A.cs", "Shared/File.cs"));
        assert!(items.matches("App/A.cs", "Shared/Dir/File.cs"));
        for path in [
            "Excluded/A.cs",
            "Escape/B.cs",
            "Conditional/C.cs",
            "Other/D.cs",
            "Shared/E.fs",
        ] {
            assert!(!items.matches("App/A.cs", path), "{path}");
        }
        fs::write(
            root.join(project),
            r#"<Project><ItemGroup>
            <Compile Include="../Shared/**/*.cs" />
            <Compile Remove="../Shared/File.cs" />
        </ItemGroup></Project>"#,
        )
        .expect("write project fixture");
        assert!(!read(root, project).matches("App/A.cs", "Shared/File.cs"));
    }

    #[test]
    fn nested_props_require_an_explicit_parent_import() {
        let workspace = tempfile::tempdir().expect("workspace");
        let root = workspace.path();
        fs::create_dir_all(root.join("App")).expect("project directory");
        let project = "App/App.csproj";
        fs::write(
            root.join(project),
            r#"<Project><ItemGroup>
            <Compile Include="$(Shared)Lib\**\*.cs" />
        </ItemGroup></Project>"#,
        )
        .expect("write project fixture");
        fs::write(
            root.join("Directory.Build.props"),
            r"<Project><PropertyGroup>
            <Shared>$(MSBuildThisFileDirectory)src\</Shared>
        </PropertyGroup></Project>",
        )
        .expect("write project fixture");
        let props = root.join("App/Directory.Build.props");
        fs::write(&props, "<Project/>").expect("write project fixture");
        let old = read(root, project);
        assert!(!old.matches("App/A.cs", "src/Lib/B.cs"));
        fs::write(props, r#"<Project><Import Project="$([MSBuild]::GetDirectoryNameOfFileAbove($(MSBuildThisFileDirectory)..\, Directory.Build.props))\Directory.Build.props" /></Project>"#).expect("write project fixture");
        let new = read(root, project);
        assert_ne!(old.fingerprint(), new.fingerprint());
        assert!(new.matches("App/A.cs", "src/Lib/B.cs"));
    }
}
