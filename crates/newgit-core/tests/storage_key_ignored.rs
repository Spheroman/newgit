//! A definition has no `storage`: a tracker in Git travels with Git, and a
//! tracker outside Git syncs whenever the project has a remote, encrypted to
//! its audience unless that is `public`. Every definition committed before
//! the key was deleted says it, and compose and split read definitions out
//! of history with unknown keys refused, so one that still says it loads
//! with the key dropped, whatever its value.
//!
//! New tests live in their own file per AGENTS.md's "Working in parallel".

mod imports;

use camino::Utf8Path;
use imports::*;
use newgit_core::tracker::TrackerDefinition;

fn parse(name: &str, text: &str) -> TrackerDefinition {
    TrackerDefinition::from_text(name, Utf8Path::new(".newgit/trackers/x.toml"), text)
        .unwrap_or_else(|error| panic!("{text:?} loads: {error}"))
}

#[test]
fn a_definition_that_still_says_storage_loads_and_drops_it() {
    for value in ["local", "remote"] {
        let text = format!("audience = \"user\"\nstorage = \"{value}\"\npaths = [\".env\"]\n");
        let definition = parse("env", &text);
        let without = parse("env", "audience = \"user\"\npaths = [\".env\"]\n");
        assert_eq!(
            (&definition.audience, &definition.paths, definition.git),
            (&without.audience, &without.paths, without.git),
        );
        let written = toml::to_string_pretty(&definition.to_file()).expect("serializes");
        assert!(!written.contains("storage"), "never written: {written}");
    }
}

/// What `storage` used to decide now follows from `git` and `audience`
/// alone: the old value changes nothing.
#[test]
fn whether_it_is_encrypted_follows_git_and_audience_alone() {
    for (text, encrypted) in [
        // Kept on this machine before; now it syncs, so it is encrypted.
        ("audience = \"user\"\nstorage = \"local\"\n", true),
        ("audience = \"project-devs\"\nstorage = \"local\"\n", true),
        ("audience = \"project-devs\"\n", true),
        ("audience = \"user:jack\"\n", true),
        // `public` syncs as plaintext, as before.
        ("audience = \"public\"\nstorage = \"remote\"\n", false),
        ("audience = \"public\"\nstorage = \"local\"\n", false),
        ("audience = \"public\"\n", false),
        // A tracker in Git travels with Git, as plaintext.
        (
            "audience = \"project-devs\"\nstorage = \"remote\"\ngit = true\npaths = [\"docs\"]\n",
            false,
        ),
    ] {
        assert_eq!(
            parse("t", text).encrypted_to_audience(),
            encrypted,
            "{text:?}"
        );
    }
}

/// A project whose history has definitions that say `storage` (every one
/// before this change): `merge`, which splits and composes from that
/// history, and `spawn` both still work, before and after the key is
/// deleted from the definitions.
#[test]
fn history_whose_definitions_say_storage_still_composes() {
    let (_guard, temp) = tempdir();
    let store = project(&temp);
    let repo = store.paths().project_root.clone();
    let trackers = repo.join(".newgit/trackers");

    // As every definition was written before: `storage` on each.
    for name in ["root", "access"] {
        let path = trackers.join(format!("{name}.toml"));
        let text = std::fs::read_to_string(&path).expect("read");
        assert!(!text.contains("storage"), "newgit no longer writes it");
        std::fs::write(&path, format!("storage = \"local\"\n{text}")).expect("write");
    }
    std::fs::write(
        trackers.join("docs.toml"),
        "audience = \"project-devs\"\nstorage = \"remote\"\ngit = true\nmount = \"docs\"\npaths = [\".\"]\n",
    )
    .expect("write docs");
    std::fs::write(
        trackers.join("env.toml"),
        "audience = \"user\"\nstorage = \"local\"\npaths = [\".env\"]\n",
    )
    .expect("write env");
    std::fs::create_dir_all(repo.join("docs")).expect("mkdir");
    std::fs::write(repo.join("docs/guide.md"), "# guide\n").expect("write guide");
    git(&repo, &["add", "-A"]);
    git(
        &repo,
        &["commit", "-q", "-m", "definitions that say storage"],
    );
    manager(&store)
        .merge("main", "main")
        .expect("publishes history whose definitions say storage");

    let spawned = manager(&store).spawn("before", None).expect("spawn");
    let workspace = spawned.branch.workspace_path.clone();
    assert_eq!(
        std::fs::read_to_string(workspace.join("docs/guide.md")).expect("composed"),
        "# guide\n"
    );

    // The key deleted, as this change does to every definition here.
    for name in ["root", "access", "docs", "env"] {
        let path = trackers.join(format!("{name}.toml"));
        let text = std::fs::read_to_string(&path).expect("read");
        let text: String = text
            .lines()
            .filter(|line| !line.starts_with("storage"))
            .map(|line| format!("{line}\n"))
            .collect();
        std::fs::write(&path, text).expect("write");
    }
    std::fs::write(repo.join("docs/guide.md"), "# guide, again\n").expect("write guide");
    git(&repo, &["add", "-A"]);
    git(&repo, &["commit", "-q", "-m", "drop storage"]);
    manager(&store)
        .merge("main", "main")
        .expect("publishes across the change");

    let spawned = manager(&store).spawn("after", None).expect("spawn");
    let workspace = spawned.branch.workspace_path.clone();
    assert_eq!(
        std::fs::read_to_string(workspace.join("docs/guide.md")).expect("composed"),
        "# guide, again\n"
    );
    let docs = manager(&store)
        .all_definitions()
        .into_iter()
        .find(|definition| definition.name == "docs")
        .expect("docs");
    assert!(docs.git && !docs.encrypted_to_audience());
}

/// `root.toml` and `access.toml` as newgit 0.11.0's `init` wrote them, with
/// `storage = "local"`, still count as untouched defaults: joining a
/// project may replace them.
#[test]
fn a_default_definition_written_with_storage_is_still_the_default() {
    use newgit_core::tracker::is_default_definition;
    for definition in [TrackerDefinition::root(), TrackerDefinition::access()] {
        let relative =
            camino::Utf8PathBuf::from(format!(".newgit/trackers/{}.toml", definition.name));
        let now = toml::to_string_pretty(&definition.to_file()).expect("serializes");
        assert!(is_default_definition(&relative, &now), "{now}");
        let (first, rest) = now.split_once('\n').expect("more than one line");
        let old = format!("{first}\nstorage = \"local\"\n{rest}");
        assert!(is_default_definition(&relative, &old), "{old}");
        let edited = old.replace("project-devs", "public");
        assert!(!is_default_definition(&relative, &edited), "{edited}");
    }
}
