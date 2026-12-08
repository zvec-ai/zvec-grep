//! Statically confirmed, direct project references. `MSBuild` conditions,
//! imports, item defaults, property expansion and transitive references are
//! not evaluated.

use std::collections::BTreeSet;
use std::path::Path;

pub(super) fn references(root: &Path, project: &str) -> BTreeSet<String> {
    let Ok(root) = root.canonicalize() else {
        return BTreeSet::new();
    };
    let project = root.join(project);
    let (Some(directory), Ok(source)) = (project.parent(), std::fs::read_to_string(&project))
    else {
        return BTreeSet::new();
    };
    let Ok(document) = roxmltree::Document::parse(&source) else {
        return BTreeSet::new();
    };
    let mut references = BTreeSet::new();
    for item in document.descendants().filter(|node| {
        node.is_element()
            && node
                .tag_name()
                .name()
                .eq_ignore_ascii_case("ProjectReference")
    }) {
        // Updates, removals and item defaults require evaluation, so they cannot establish
        // an unconditional reference using this deliberately static reader.
        if item.attribute("Remove").is_some()
            || item.attribute("Update").is_some()
            || item
                .parent()
                .is_some_and(|parent| parent.has_tag_name("ItemDefinitionGroup"))
        {
            return BTreeSet::new();
        }
        // Exclusions can remove this item after Include expansion. Without
        // evaluating their paths and expressions, no reference is confirmed.
        if item
            .attribute("Exclude")
            .is_some_and(|value| !value.trim().is_empty())
        {
            continue;
        }
        if !item.parent().is_some_and(|group| {
            group.has_tag_name("ItemGroup")
                && group
                    .parent()
                    .is_some_and(|parent| parent.has_tag_name("Project"))
        }) || item
            .ancestors()
            .any(|node| node.attribute("Condition").is_some())
        {
            continue;
        }
        if !metadata_allows(item, "ReferenceOutputAssembly", |value| {
            value.eq_ignore_ascii_case("true")
        }) || !metadata_allows(item, "Aliases", |value| {
            value.split(',').any(|alias| alias.trim() == "global")
        }) {
            continue;
        }
        let Some(include) = item.attribute("Include") else {
            continue;
        };
        // Normalize Windows-style MSBuild paths on every host. Expressions,
        // globs and item lists require evaluation and supply no evidence here.
        if include.contains(['$', '@', '%', '*', '?', ';']) {
            continue;
        }
        let Ok(target) = directory.join(include.replace('\\', "/")).canonicalize() else {
            continue;
        };
        if target.is_file()
            && target
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("csproj"))
            && let Ok(relative) = target.strip_prefix(&root)
            && let Some(relative) = relative.to_str()
        {
            references.insert(relative.to_owned());
        }
    }
    references
}

fn metadata_allows(
    item: roxmltree::Node<'_, '_>,
    name: &str,
    allows: impl Fn(&str) -> bool,
) -> bool {
    item.attributes()
        .filter(|attribute| attribute.name().eq_ignore_ascii_case(name))
        .all(|attribute| allows(attribute.value().trim()))
        && item
            .children()
            .filter(|node| node.is_element() && node.tag_name().name().eq_ignore_ascii_case(name))
            .all(|node| {
                node.attribute("Condition").is_none()
                    && node.text().is_some_and(|value| allows(value.trim()))
            })
}

#[cfg(test)]
mod tests {
    use super::references;
    use std::{fs, path::Path};

    #[test]
    fn only_unconditional_compilation_references_are_visible() {
        let workspace = tempfile::tempdir().expect("workspace");
        let root = workspace.path();
        fs::create_dir(root.join("App")).expect("app directory");
        fs::create_dir(root.join("Lib")).expect("library directory");
        fs::write(root.join("Lib/Lib.csproj"), "<Project />").expect("library project");
        let project = Path::new("App").join("App.csproj");
        let expected = Path::new("Lib")
            .join("Lib.csproj")
            .to_string_lossy()
            .into_owned();
        for (item, visible) in [
            (r#"<ProjectReference Include="..\Lib\Lib.csproj" />"#, true),
            (r#"<projectreference Include="../Lib/Lib.csproj" />"#, true),
            (
                r#"<ProjectReference Include="../Lib/Lib.csproj" Aliases="global,Named" />"#,
                true,
            ),
            (
                r#"<ProjectReference Include="../Lib/Lib.csproj" Condition="false" />"#,
                false,
            ),
            (
                r#"<ProjectReference Include="../Lib/Lib.csproj" Exclude="../Lib/Lib.csproj" />"#,
                false,
            ),
            (
                r#"<ProjectReference Include="../Lib/Lib.csproj" Exclude="$(ExcludedProjects)" />"#,
                false,
            ),
            (
                r#"<ProjectReference Include="../Lib/Lib.csproj" ReferenceOutputAssembly="false" />"#,
                false,
            ),
            (
                r#"<ProjectReference Include="../Lib/Lib.csproj"><ReferenceOutputAssembly>false</ReferenceOutputAssembly></ProjectReference>"#,
                false,
            ),
            (
                r#"<projectreference Include="../Lib/Lib.csproj"><referenceoutputassembly>false</referenceoutputassembly></projectreference>"#,
                false,
            ),
            (
                r#"<ProjectReference Include="../Lib/Lib.csproj" Aliases="Named" />"#,
                false,
            ),
            (
                r#"<ProjectReference Include="../Lib/Lib.csproj" aliases="Named" />"#,
                false,
            ),
            (
                r#"<ProjectReference Include="../Lib/$(Name).csproj" />"#,
                false,
            ),
            (
                r#"<ProjectReference Include="../Lib/Lib.csproj" /><ProjectReference Remove="../Lib/Lib.csproj" />"#,
                false,
            ),
        ] {
            fs::write(
                root.join(&project),
                format!("<Project><ItemGroup>{item}</ItemGroup></Project>"),
            )
            .expect("app project");
            let actual = references(root, project.to_str().expect("project path"));
            assert_eq!(actual.contains(&expected), visible, "{item}");
        }
        for source in [
            r#"<Project><ItemDefinitionGroup><ProjectReference><ReferenceOutputAssembly>false</ReferenceOutputAssembly></ProjectReference></ItemDefinitionGroup><ItemGroup><ProjectReference Include="../Lib/Lib.csproj" /></ItemGroup></Project>"#,
            r#"<Project><ItemGroup><ProjectReference Include="../Lib/Lib.csproj" /></ItemGroup><ItemDefinitionGroup><projectreference><referenceoutputassembly>false</referenceoutputassembly></projectreference></ItemDefinitionGroup></Project>"#,
            r#"<Project><ItemGroup Condition="false"><ProjectReference Include="../Lib/Lib.csproj" /></ItemGroup></Project>"#,
            r#"<Project><Target Name="Build"><ItemGroup><ProjectReference Include="../Lib/Lib.csproj" /></ItemGroup></Target></Project>"#,
            "<Project>",
        ] {
            fs::write(root.join(&project), source).expect("app project");
            assert!(references(root, project.to_str().expect("project path")).is_empty());
        }
    }
}
