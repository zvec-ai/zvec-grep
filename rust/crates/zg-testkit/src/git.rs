use std::{path::Path, process::Command};

/// Keep fixture commands out of the invoking repository, even under Git hooks.
pub fn isolate_git(command: &mut Command, home: &Path) {
    command
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("XDG_CONFIG_HOME", home)
        .env("GIT_CONFIG_NOSYSTEM", "1");
    for key in [
        "GIT_CONFIG_GLOBAL",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_TEMPLATE_DIR",
    ] {
        command.env_remove(key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_writes_only_to_the_fixture() -> std::io::Result<()> {
        let outside = tempfile::tempdir()?;
        let repo = tempfile::tempdir()?;
        std::fs::write(repo.path().join("file"), "fixture")?;
        for args in [["init", "-q"], ["add", "file"]] {
            let mut git = Command::new("git");
            git.current_dir(repo.path())
                .env("GIT_DIR", outside.path().join(".git"))
                .env("GIT_WORK_TREE", outside.path())
                .env("GIT_INDEX_FILE", outside.path().join("index"))
                .env("GIT_OBJECT_DIRECTORY", outside.path().join("objects"));
            isolate_git(&mut git, repo.path());
            let output = git.args(args).output()?;
            assert!(output.status.success(), "{output:?}");
        }
        assert!(repo.path().join(".git/index").is_file());
        assert!(outside.path().read_dir()?.next().is_none());
        Ok(())
    }
}
