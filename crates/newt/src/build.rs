//! `newt build`: a newt with mods built in. It writes a small Cargo project
//! whose `main` is [`Newt`](crate::app::Newt) with each mod's `newt_mod()`,
//! builds it with cargo, and copies the binary out. The project stays in
//! `.newt-build`, so building again with the same mods is quick. It starts
//! from newt's own Cargo.lock, so newt's dependencies are the versions newt
//! was released and tested with; only the mods' own are resolved fresh.
//!
//! Every mod builds against the one newt chosen with `--newt`, whichever
//! release of newt its own Cargo.toml names: newt's git URL is patched to
//! that newt, fetched into `.newt-build` when it comes from git.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, bail};
use toml::{Table, Value};

const USAGE: &str =
    "usage: newt build [--out PATH] [--features LIST] [--newt SOURCE] [NAME=SOURCE]...
NAME    a crate exporting `pub fn newt_mod() -> impl Mod`
SOURCE  git:URL#PIN, a tag or commit, or path:DIR";

pub(crate) const NEWT_GIT: &str = "https://github.com/JulianBouchard/newt";
const PROJECT: &str = ".newt-build";
const NEWT_LOCK: &str = include_str!("../../../Cargo.lock");

#[derive(Debug)]
struct Build {
    mods: Vec<ModCrate>,
    newt: Source,
    features: Vec<String>,
    out: PathBuf,
}

#[derive(Debug)]
struct ModCrate {
    name: String,
    source: Source,
}

#[derive(Debug, PartialEq, Eq)]
enum Source {
    Path(PathBuf),
    Git { url: String, pin: String },
}

/// Runs `newt build` with its arguments.
pub fn run(args: &[String]) -> anyhow::Result<()> {
    let build = parse(args)?;
    let project = Path::new(PROJECT);
    std::fs::create_dir_all(project).with_context(|| format!("creating {PROJECT}"))?;
    let newt = newt_crate(&build.newt, project)?;
    std::fs::write(project.join("Cargo.toml"), manifest(&build, &newt)?)?;
    std::fs::write(project.join("main.rs"), main_rs(&build.mods))?;
    std::fs::write(project.join("Cargo.lock"), NEWT_LOCK)?;
    let status = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_owned()))
        .args(["build", "--release", "--manifest-path"])
        .arg(project.join("Cargo.toml"))
        .status()
        .context("running cargo, which newt build needs on the PATH")?;
    if !status.success() {
        bail!("cargo build failed ({status})");
    }
    let target =
        std::env::var_os("CARGO_TARGET_DIR").map_or_else(|| project.join("target"), PathBuf::from);
    let binary = target.join("release").join("newt");
    put_in_place(&binary, &build.out)
        .with_context(|| format!("copying {} to {}", binary.display(), build.out.display()))?;
    let names: Vec<&str> = build
        .mods
        .iter()
        .map(|module| module.name.as_str())
        .chain(build.features.iter().map(String::as_str))
        .collect();
    writeln!(
        std::io::stderr(),
        "built {} with {}",
        build.out.display(),
        names.join(", ")
    )?;
    Ok(())
}

/// Copies `binary` to `out` through a rename: `out` may be the newt that is
/// running this build, which cannot be written to.
fn put_in_place(binary: &Path, out: &Path) -> std::io::Result<()> {
    let mut new = out.as_os_str().to_owned();
    new.push(".new");
    std::fs::copy(binary, &new)?;
    std::fs::rename(&new, out)
}

fn parse(args: &[String]) -> anyhow::Result<Build> {
    let mut build = Build {
        mods: Vec::new(),
        newt: Source::Git {
            url: NEWT_GIT.to_owned(),
            pin: format!("v{}", env!("CARGO_PKG_VERSION")),
        },
        features: Vec::new(),
        out: PathBuf::from("newt"),
    };
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = |flag: &str| {
            args.next()
                .cloned()
                .with_context(|| format!("{flag} needs a value\n{USAGE}"))
        };
        match arg.as_str() {
            "--out" => build.out = PathBuf::from(value("--out")?),
            "--newt" => build.newt = source(&value("--newt")?)?,
            "--features" => {
                build.features = value("--features")?
                    .split(',')
                    .map(str::trim)
                    .filter(|feature| !feature.is_empty())
                    .map(str::to_owned)
                    .collect();
            }
            "-h" | "--help" => bail!("{USAGE}"),
            flag if flag.starts_with('-') => bail!("unknown option {flag}\n{USAGE}"),
            module => build.mods.push(mod_crate(module)?),
        }
    }
    if build.mods.is_empty() && build.features.is_empty() {
        bail!("name a mod or a feature to build in\n{USAGE}");
    }
    Ok(build)
}

fn mod_crate(arg: &str) -> anyhow::Result<ModCrate> {
    let (name, spec) = arg
        .split_once('=')
        .with_context(|| format!("`{arg}` needs a source, as NAME=SOURCE\n{USAGE}"))?;
    let valid = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !valid {
        bail!("`{name}` is not a crate name");
    }
    Ok(ModCrate {
        name: name.to_owned(),
        source: source(spec)?,
    })
}

fn source(spec: &str) -> anyhow::Result<Source> {
    if let Some(path) = spec.strip_prefix("path:") {
        let path = std::path::absolute(path).with_context(|| format!("path {path}"))?;
        return Ok(Source::Path(path));
    }
    if let Some(git) = spec.strip_prefix("git:") {
        let (url, pin) = git
            .split_once('#')
            .with_context(|| format!("`{spec}` needs a tag or commit, as git:URL#PIN"))?;
        return Ok(Source::Git {
            url: url.to_owned(),
            pin: pin.to_owned(),
        });
    }
    bail!("`{spec}` is not a source\n{USAGE}")
}

/// The folder of the `newt` crate to build on: `--newt` as given, or a
/// checkout of it at its pin, fetched once into `project`.
fn newt_crate(source: &Source, project: &Path) -> anyhow::Result<PathBuf> {
    match source {
        Source::Path(path) => Ok(path.clone()),
        Source::Git { url, pin } => {
            let named: String = format!("{url}#{pin}")
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            let checkout = std::path::absolute(project.join(format!("newt-{named}")))?;
            if !checkout.exists() {
                fetch(url, pin, &checkout)?;
            }
            Ok(checkout.join("crates").join("newt"))
        }
    }
}

/// Fetches `url` at `pin` into `into`. A fetch that fails leaves nothing at
/// `into`, so the next build fetches again.
fn fetch(url: &str, pin: &str, into: &Path) -> anyhow::Result<()> {
    let partial = into.with_extension("partial");
    if partial.exists() {
        std::fs::remove_dir_all(&partial)?;
    }
    std::fs::create_dir_all(&partial)?;
    git(&partial, &["init", "-q"])?;
    git(&partial, &["fetch", "-q", "--depth", "1", url, pin])?;
    git(&partial, &["checkout", "-q", "FETCH_HEAD"])?;
    std::fs::rename(&partial, into)?;
    Ok(())
}

fn git(directory: &Path, args: &[&str]) -> anyhow::Result<()> {
    let status = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(args)
        .status()
        .context("running git, which newt build needs to fetch newt")?;
    if !status.success() {
        bail!("git {} failed ({status})", args.join(" "));
    }
    Ok(())
}

fn dependency(source: &Source) -> Table {
    let mut entry = Table::new();
    match source {
        Source::Path(path) => {
            entry.insert("path".into(), path.display().to_string().into());
        }
        Source::Git { url, pin } => {
            let is_rev = pin.len() >= 7 && pin.chars().all(|c| c.is_ascii_hexdigit());
            entry.insert("git".into(), url.clone().into());
            entry.insert(
                if is_rev { "rev" } else { "tag" }.into(),
                pin.clone().into(),
            );
        }
    }
    entry
}

/// The generated project's Cargo.toml, building on the `newt` crate in
/// `newt_dir`.
fn manifest(build: &Build, newt_dir: &Path) -> anyhow::Result<String> {
    let mut package = Table::new();
    package.insert("name".into(), "newt-custom".into());
    package.insert("version".into(), env!("CARGO_PKG_VERSION").into());
    package.insert("edition".into(), "2024".into());
    package.insert("publish".into(), false.into());

    let mut bin = Table::new();
    bin.insert("name".into(), "newt".into());
    bin.insert("path".into(), "main.rs".into());

    let chosen = dependency(&Source::Path(newt_dir.to_owned()));
    let mut newt = chosen.clone();
    newt.insert("default-features".into(), false.into());
    let features: Vec<Value> = build
        .features
        .iter()
        .cloned()
        .map(Value::from)
        .chain(std::iter::once(Value::from("embedded-postgres")))
        .collect();
    newt.insert("features".into(), features.into());

    let mut tokio = Table::new();
    tokio.insert("version".into(), "1".into());
    tokio.insert(
        "features".into(),
        vec![Value::from("rt-multi-thread"), Value::from("macros")].into(),
    );

    let mut dependencies = Table::new();
    dependencies.insert("anyhow".into(), "1".into());
    dependencies.insert("newt".into(), newt.into());
    dependencies.insert("tokio".into(), tokio.into());
    for module in &build.mods {
        if dependencies.contains_key(&module.name) {
            bail!(
                "`{}` is named twice, or clashes with newt's own",
                module.name
            );
        }
        dependencies.insert(module.name.clone(), dependency(&module.source).into());
    }

    let mut release = Table::new();
    release.insert("lto".into(), "thin".into());
    release.insert("codegen-units".into(), 1.into());
    let mut profile = Table::new();
    profile.insert("release".into(), release.into());

    let mut patched = Table::new();
    patched.insert("newt".into(), chosen.into());
    let mut patch = Table::new();
    patch.insert(NEWT_GIT.into(), patched.clone().into());
    if let Source::Git { url, .. } = &build.newt {
        patch.insert(url.clone(), patched.into());
    }

    let mut manifest = Table::new();
    manifest.insert("package".into(), package.into());
    manifest.insert("bin".into(), vec![Value::from(bin)].into());
    manifest.insert("dependencies".into(), dependencies.into());
    manifest.insert("profile".into(), profile.into());
    manifest.insert("patch".into(), patch.into());
    manifest.insert("workspace".into(), Table::new().into());
    Ok(toml::to_string(&manifest)?)
}

/// The generated project's `main`: newt with each mod, in order.
fn main_rs(mods: &[ModCrate]) -> String {
    let mut with = String::new();
    for module in mods {
        with.push_str("        .with(");
        with.push_str(&module.name.replace('-', "_"));
        with.push_str("::newt_mod())\n");
    }
    format!(
        "#[global_allocator]\nstatic ALLOCATOR: newt::Allocator = newt::Allocator;\n\n#[tokio::main]\nasync fn main() -> anyhow::Result<()> {{\n    newt::app::Newt::from_env()?\n{with}        .serve()\n        .await\n}}\n"
    )
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    fn manifest_of(build: &Build) -> Table {
        toml::from_str(&manifest(build, Path::new("/src/newt/crates/newt")).unwrap()).unwrap()
    }

    #[test]
    fn mods_come_from_a_path_or_a_pinned_git_repository() {
        let build = parse(&args(
            "newt-mod-clock=path:/src/clock hook=git:https://example.com/hook.git#v0.2.0",
        ))
        .unwrap();

        let sources: Vec<&Source> = build.mods.iter().map(|module| &module.source).collect();
        assert_eq!(
            sources,
            [
                &Source::Path(PathBuf::from("/src/clock")),
                &Source::Git {
                    url: "https://example.com/hook.git".to_owned(),
                    pin: "v0.2.0".to_owned()
                },
            ]
        );
        assert_eq!(
            build.newt,
            Source::Git {
                url: NEWT_GIT.to_owned(),
                pin: format!("v{}", env!("CARGO_PKG_VERSION")),
            },
            "newt comes from its own release unless --newt names another"
        );
    }

    #[test]
    fn a_mod_without_a_source_or_pin_or_named_twice_is_refused() {
        assert!(parse(&args("clock")).is_err());
        assert!(parse(&args("clock=0.3")).is_err());
        assert!(parse(&args("clock=git:https://example.com/clock.git")).is_err());
        assert!(parse(&args("cl/ock=path:.")).is_err());
        assert!(parse(&args("--out ./newt")).is_err());
        assert!(parse(&args("--colour clock=path:.")).is_err());
        let twice = parse(&args("clock=path:a clock=path:b")).unwrap();
        assert!(manifest(&twice, Path::new("/src/newt/crates/newt")).is_err());
    }

    #[test]
    fn every_mod_builds_against_the_chosen_newt_whatever_release_it_names() {
        let build = parse(&args(
            "--newt git:https://example.com/fork.git#v9.0.0 clock=path:.",
        ))
        .unwrap();

        let manifest = manifest_of(&build);

        let chosen = Some("/src/newt/crates/newt");
        assert_eq!(manifest["dependencies"]["newt"]["path"].as_str(), chosen);
        assert_eq!(
            manifest["dependencies"]["newt"]["default-features"].as_bool(),
            Some(false)
        );
        for url in [NEWT_GIT, "https://example.com/fork.git"] {
            assert_eq!(
                manifest["patch"][url]["newt"]["path"].as_str(),
                chosen,
                "{url}"
            );
        }
    }

    #[test]
    fn newt_from_git_is_fetched_once_at_its_pin() {
        let repository = tempfile::tempdir().unwrap();
        let crate_dir = repository.path().join("crates").join("newt");
        std::fs::create_dir_all(&crate_dir).unwrap();
        std::fs::write(crate_dir.join("Cargo.toml"), "[package]\nname = \"newt\"\n").unwrap();
        let in_repository = |args: &[&str]| {
            let status = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
                .arg(repository.path())
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?}");
        };
        in_repository(&["init", "-q"]);
        in_repository(&["add", "."]);
        in_repository(&["commit", "-q", "-m", "newt"]);
        in_repository(&["tag", "v9.0.0"]);
        let project = tempfile::tempdir().unwrap();
        let source = Source::Git {
            url: format!("file://{}", repository.path().display()),
            pin: "v9.0.0".to_owned(),
        };

        let fetched = newt_crate(&source, project.path()).unwrap();
        in_repository(&["tag", "-d", "v9.0.0"]);
        let again = newt_crate(&source, project.path()).unwrap();

        assert!(fetched.join("Cargo.toml").exists());
        assert_eq!(fetched, again, "the second build reuses the checkout");
    }

    #[test]
    fn a_git_pin_that_looks_like_a_commit_is_a_rev() {
        let build = parse(&args(
            "a=git:https://example.com/a.git#0a1b2c3d b=git:https://example.com/b.git#v1.0.0",
        ))
        .unwrap();
        let manifest = manifest_of(&build);

        assert_eq!(
            manifest["dependencies"]["a"]["rev"].as_str(),
            Some("0a1b2c3d")
        );
        assert_eq!(
            manifest["dependencies"]["b"]["tag"].as_str(),
            Some("v1.0.0")
        );
    }

    #[test]
    fn features_alone_are_enough_to_build() {
        let build = parse(&args("--features sled")).unwrap();

        assert!(build.mods.is_empty());
        assert_eq!(build.features, ["sled"]);
        assert!(parse(&[]).is_err());
    }

    #[test]
    fn features_reach_newt_and_embedded_postgres_stays() {
        let build = parse(&args("--features redb,sled clock=path:.")).unwrap();
        let manifest = manifest_of(&build);

        let features: Vec<&str> = manifest["dependencies"]["newt"]["features"]
            .as_array()
            .unwrap()
            .iter()
            .map(|feature| feature.as_str().unwrap())
            .collect();
        assert_eq!(features, ["redb", "sled", "embedded-postgres"]);
    }

    #[test]
    fn main_builds_newt_with_each_mod_in_order() {
        let build = parse(&args("newt-mod-clock=path:a dead-letter=path:b")).unwrap();

        let main = main_rs(&build.mods);

        let first = main.find("newt_mod_clock::newt_mod()").unwrap();
        let second = main.find("dead_letter::newt_mod()").unwrap();
        assert!(first < second, "{main}");
    }
}
