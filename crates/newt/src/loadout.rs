//! `newt loadout`: a server.toml put together from parts, and what it takes
//! to run it. The parts are data, in `loadout.toml`, which the Customize
//! page of the docs reads too.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

use crate::build::NEWT_GIT;
use crate::config::ServerConfig;

const USAGE: &str = "usage: newt loadout [--SLOT PART]... [--mod MOD]... [--out PATH]
       newt loadout --list | --json
SLOT    brain, backpack, skin, tail, footprints or model; --list shows each one's parts
--out   write server.toml to PATH, which must not exist yet, instead of stdout
--json  the whole list of parts, for tools";

const CATALOGUE: &str = include_str!("../loadout.toml");
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Cells in a stat's bar.
const BAR: u32 = 20;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Catalogue {
    /// The optional cargo features the released newt has built in.
    prebuilt: Vec<String>,
    #[serde(rename = "table")]
    tables: Vec<BaseTable>,
    #[serde(rename = "slot")]
    slots: Vec<Slot>,
    #[serde(rename = "mod")]
    mods: Vec<Part>,
    #[serde(rename = "stat")]
    stats: Vec<Stat>,
    #[serde(rename = "rule")]
    rules: Vec<Rule>,
}

/// A server.toml table and the lines it has whatever the parts are.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct BaseTable {
    name: String,
    #[serde(default)]
    lines: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Slot {
    id: String,
    title: String,
    about: String,
    default: String,
    #[serde(rename = "part")]
    parts: Vec<Part>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Part {
    id: String,
    title: String,
    /// What sets it apart, in a few words, for the drawing on the Customize
    /// page.
    spec: String,
    about: String,
    /// The lines this part adds, by table.
    #[serde(default)]
    config: BTreeMap<String, Vec<String>>,
    /// The environment variables it needs, and what goes in them.
    #[serde(default)]
    env: BTreeMap<String, String>,
    /// The cargo features it needs.
    #[serde(default)]
    features: Vec<String>,
    /// The mod crate it needs built in, from newt's own repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    build: Option<String>,
}

/// What a loadout is like, on a scale from 0 to `max`.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Stat {
    id: String,
    title: String,
    about: String,
    max: u32,
    /// What it was measured in; a stat without one is told in words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unit: Option<String>,
    #[serde(default)]
    less_is_better: bool,
    #[serde(rename = "value")]
    values: Vec<StatValue>,
}

/// Where a stat stands when each of `parts` is chosen.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StatValue {
    parts: BTreeMap<String, String>,
    amount: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    words: Option<String>,
}

/// What holds when each of `parts` (slot to part) is chosen.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Rule {
    parts: BTreeMap<String, String>,
    /// Why they do not go together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refuse: Option<String>,
    /// What is worth knowing when they do.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    note: Option<String>,
}

impl Catalogue {
    fn read() -> anyhow::Result<Self> {
        toml::from_str(CATALOGUE).context("reading newt's own loadout.toml")
    }

    /// Writes the parts as text, one slot after another.
    fn write_list(&self, out: &mut impl Write) -> std::io::Result<()> {
        for slot in &self.slots {
            writeln!(out, "--{}  {}", slot.id, slot.about)?;
            for part in &slot.parts {
                let default = if part.id == slot.default {
                    " (default)"
                } else {
                    ""
                };
                writeln!(out, "    {:<10} {}{default}", part.id, part.about)?;
            }
            writeln!(out)?;
        }
        writeln!(
            out,
            "--mod  Extras you build into newt. Pick as many as you like."
        )?;
        for part in &self.mods {
            writeln!(out, "    {:<10} {}", part.id, part.about)?;
        }
        Ok(())
    }
}

/// One part in every slot, and the mods on top.
#[derive(Debug)]
struct Loadout<'a> {
    catalogue: &'a Catalogue,
    parts: Vec<&'a Part>,
    notes: Vec<&'a str>,
    stats: Vec<(&'a Stat, Option<&'a StatValue>)>,
}

impl<'a> Loadout<'a> {
    /// `chosen` by slot, each other slot's default, and `mods`.
    fn assemble(
        catalogue: &'a Catalogue,
        chosen: &BTreeMap<String, String>,
        mods: &BTreeSet<String>,
    ) -> anyhow::Result<Self> {
        let mut parts = Vec::new();
        for slot in &catalogue.slots {
            let id = chosen.get(&slot.id).unwrap_or(&slot.default);
            parts.push(find(&slot.parts, id).with_context(|| format!("--{}", slot.id))?);
        }
        let chosen: BTreeMap<&str, &str> = catalogue
            .slots
            .iter()
            .zip(&parts)
            .map(|(slot, part)| (slot.id.as_str(), part.id.as_str()))
            .collect();
        let holds = |wanted: &BTreeMap<String, String>| {
            wanted
                .iter()
                .all(|(slot, part)| chosen.get(slot.as_str()) == Some(&part.as_str()))
        };
        let mut notes = Vec::new();
        for rule in catalogue.rules.iter().filter(|rule| holds(&rule.parts)) {
            if let Some(reason) = &rule.refuse {
                bail!("{reason}");
            }
            notes.extend(rule.note.as_deref());
        }
        let stats = catalogue
            .stats
            .iter()
            .map(|stat| (stat, stat.values.iter().find(|value| holds(&value.parts))))
            .collect();
        for id in mods {
            find(&catalogue.mods, id).context("--mod")?;
        }
        parts.extend(catalogue.mods.iter().filter(|part| mods.contains(&part.id)));
        Ok(Self {
            catalogue,
            parts,
            notes,
            stats,
        })
    }

    fn server_toml(&self) -> String {
        let mut tables: Vec<(&str, Vec<&str>)> = self
            .catalogue
            .tables
            .iter()
            .map(|table| {
                let lines = table.lines.iter().map(String::as_str).collect();
                (table.name.as_str(), lines)
            })
            .collect();
        for (name, lines) in self.parts.iter().flat_map(|part| &part.config) {
            let lines = lines.iter().map(String::as_str);
            match tables.iter_mut().find(|(table, _)| table == name) {
                Some((_, known)) => known.extend(lines),
                None => tables.push((name, lines.collect())),
            }
        }
        let written: Vec<String> = tables
            .into_iter()
            .filter(|(_, lines)| !lines.is_empty())
            .map(|(name, lines)| format!("[{name}]\n{}\n", lines.join("\n")))
            .collect();
        written.join("\n")
    }

    /// The `newt build` line this loadout needs, or `None` when the released
    /// newt runs it as it is.
    fn build_command(&self) -> Option<String> {
        let mods: Vec<String> = self
            .parts
            .iter()
            .filter_map(|part| part.build.as_ref())
            .map(|name| format!(" {name}=git:{NEWT_GIT}#v{VERSION}"))
            .collect();
        let features: Vec<&str> = self.features().collect();
        let prebuilt =
            |feature: &&str| self.catalogue.prebuilt.iter().any(|built| built == feature);
        if mods.is_empty() && features.iter().all(prebuilt) {
            return None;
        }
        let features = if features.is_empty() {
            String::new()
        } else {
            format!(" --features {}", features.join(","))
        };
        Some(format!("newt build{features}{}", mods.concat()))
    }

    fn features(&self) -> impl Iterator<Item = &'a str> {
        self.parts
            .iter()
            .flat_map(|part| part.features.iter().map(String::as_str))
    }

    /// Writes a bar for each stat, with what it stands for.
    fn write_stats(&self, out: &mut impl Write) -> std::io::Result<()> {
        for (stat, value) in &self.stats {
            let filled = value.map_or(0, |value| value.amount * BAR / stat.max);
            let bar: String = (0..BAR)
                .map(|cell| if cell < filled { '█' } else { '░' })
                .collect();
            let reading = match value {
                None => "not measured".to_owned(),
                Some(StatValue {
                    words: Some(words), ..
                }) => words.clone(),
                Some(value) => {
                    let unit = stat.unit.as_deref().unwrap_or_default();
                    format!("{} {unit}", value.amount)
                }
            };
            writeln!(out, "{:<12} {bar} {reading}", stat.title)?;
        }
        writeln!(
            out,
            "At 1,000 busy sessions on 2 CPUs, with a sped-up model: {NEWT_GIT}/blob/v{VERSION}/docs/storage.md\n"
        )
    }

    /// Writes what is left to do before newt runs `config`.
    fn write_next_steps(&self, config: &str, out: &mut impl Write) -> std::io::Result<()> {
        for note in &self.notes {
            writeln!(out, "Note: {note}\n")?;
        }
        writeln!(out, "Set:")?;
        let base = self.catalogue.tables.iter().map(|table| &table.env);
        let parts = self.parts.iter().map(|part| &part.env);
        for (name, about) in base.chain(parts).flatten() {
            writeln!(out, "  {name}  {about}")?;
        }
        if let Some(command) = self.build_command() {
            writeln!(
                out,
                "\nBuild it, with cargo and git installed:\n  {command}"
            )?;
        } else {
            writeln!(
                out,
                "\nThe released newt runs it:\n  {NEWT_GIT}/releases/tag/v{VERSION}"
            )?;
        }
        writeln!(out, "\nRun it:\n  NEWT_CONFIG={config} ./newt")
    }
}

/// The config of a newt that lives as long as one `newt chat`: agent
/// `assistant` at `mcp`, everything in memory and one attempt per turn.
/// `model` is a part of the model slot, and the model's own name after a `:`
/// if not the part's.
pub(crate) fn for_chat(model: &str, mcp: &str, token_env: &str) -> anyhow::Result<ServerConfig> {
    let (part, name) = match model.split_once(':') {
        Some((part, name)) => (part, Some(name)),
        None => (model, None),
    };
    let chosen = [
        ("backpack", "memory"),
        ("skin", "glass"),
        ("tail", "1-try"),
        ("footprints", "none"),
        ("model", part),
    ];
    let chosen = chosen
        .map(|(slot, part)| (slot.to_owned(), part.to_owned()))
        .into();
    let catalogue = Catalogue::read()?;
    let written = Loadout::assemble(&catalogue, &chosen, &BTreeSet::new())?.server_toml();
    let mut config = ServerConfig::parse(&written)?;
    for agent in config.agents.values_mut() {
        mcp.clone_into(&mut agent.mcp);
        token_env.clone_into(&mut agent.token_env);
        agent.live_stream = true;
    }
    for route in config.routes.values_mut() {
        if let Some(name) = name {
            name.clone_into(&mut route.model);
        }
    }
    Ok(config)
}

fn find<'a>(parts: &'a [Part], id: &str) -> anyhow::Result<&'a Part> {
    parts.iter().find(|part| part.id == id).with_context(|| {
        let known: Vec<&str> = parts.iter().map(|part| part.id.as_str()).collect();
        format!("there is no `{id}`, only {}", known.join(", "))
    })
}

/// Runs `newt loadout` with its arguments.
pub fn run(args: &[String]) -> anyhow::Result<()> {
    let catalogue = Catalogue::read()?;
    let mut stdout = std::io::stdout().lock();
    match args {
        [flag] if flag == "--list" => {
            catalogue.write_list(&mut stdout)?;
            return Ok(());
        }
        [flag] if flag == "--json" => {
            serde_json::to_writer_pretty(&mut stdout, &catalogue)?;
            writeln!(stdout)?;
            return Ok(());
        }
        _ => {}
    }
    let (loadout, out) = parse(&catalogue, args)?;
    let written = loadout.server_toml();
    let config = if let Some(path) = &out {
        write_new(path, &written)?;
        path.display().to_string()
    } else {
        write!(stdout, "{written}")?;
        "server.toml".to_owned()
    };
    let mut stderr = std::io::stderr().lock();
    writeln!(stderr)?;
    loadout.write_stats(&mut stderr)?;
    loadout.write_next_steps(&config, &mut stderr)?;
    Ok(())
}

fn parse<'a>(
    catalogue: &'a Catalogue,
    args: &[String],
) -> anyhow::Result<(Loadout<'a>, Option<PathBuf>)> {
    let mut chosen = BTreeMap::new();
    let mut mods = BTreeSet::new();
    let mut out = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let option = arg
            .strip_prefix("--")
            .filter(|option| *option != "help")
            .with_context(|| USAGE)?;
        let known =
            matches!(option, "mod" | "out") || catalogue.slots.iter().any(|slot| slot.id == option);
        if !known {
            bail!("unknown option {arg}\n{USAGE}");
        }
        let value = args
            .next()
            .with_context(|| format!("{arg} needs a value\n{USAGE}"))?;
        match option {
            "mod" => {
                mods.insert(value.clone());
            }
            "out" => out = Some(PathBuf::from(value)),
            slot => {
                if chosen.insert(slot.to_owned(), value.clone()).is_some() {
                    bail!("{arg} is given twice, and a slot holds one part");
                }
            }
        }
    }
    Ok((Loadout::assemble(catalogue, &chosen, &mods)?, out))
}

fn write_new(path: &Path, text: &str) -> anyhow::Result<()> {
    std::fs::File::create_new(path)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    #![expect(clippy::unwrap_used, reason = "tests fail loudly on setup errors")]

    use super::*;

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    /// Every way to fill the slots, with no mods and with all of them.
    fn every_choice(catalogue: &Catalogue) -> Vec<BTreeMap<String, String>> {
        catalogue
            .slots
            .iter()
            .fold(vec![BTreeMap::new()], |choices, slot| {
                let with = |choice: &BTreeMap<String, String>, part: &Part| {
                    let mut choice = choice.clone();
                    choice.insert(slot.id.clone(), part.id.clone());
                    choice
                };
                choices
                    .iter()
                    .flat_map(|choice| slot.parts.iter().map(|part| with(choice, part)))
                    .collect()
            })
    }

    #[test]
    fn every_loadout_that_is_not_refused_is_a_config_newt_accepts() {
        let catalogue = Catalogue::read().unwrap();
        let all_mods: BTreeSet<String> =
            catalogue.mods.iter().map(|part| part.id.clone()).collect();
        let mut accepted = 0;
        for choice in every_choice(&catalogue) {
            let Ok(loadout) = Loadout::assemble(&catalogue, &choice, &all_mods) else {
                continue;
            };
            let written = loadout.server_toml();
            let refused = ServerConfig::parse(&written).err();
            assert!(refused.is_none(), "{choice:?}: {refused:?}\n{written}");
            accepted += 1;
        }
        assert!(accepted > 1000, "only {accepted} loadouts were accepted");
    }

    #[test]
    fn a_chat_runs_the_given_core_on_the_given_model() {
        let config = for_chat("local:llama3.3:70b", "stdio:node a.js", "T").unwrap();
        assert_eq!(config.agents["assistant"].mcp, "stdio:node a.js");
        assert_eq!(config.routes["main"].model, "llama3.3:70b");
        assert!(for_chat("gpt", "http://a", "T").is_err());
    }

    #[test]
    fn rules_and_stats_name_parts_that_exist() {
        let catalogue = Catalogue::read().unwrap();
        let rules = catalogue.rules.iter().map(|rule| &rule.parts);
        let values = catalogue.stats.iter().flat_map(|stat| &stat.values);
        for (slot, part) in rules.chain(values.map(|value| &value.parts)).flatten() {
            let slot = catalogue.slots.iter().find(|known| known.id == *slot);
            assert!(find(&slot.unwrap().parts, part).is_ok());
        }
    }

    #[test]
    fn a_stat_reads_the_chosen_parts() {
        let catalogue = Catalogue::read().unwrap();
        let read = |line: &str| {
            let (loadout, _) = parse(&catalogue, &args(line)).unwrap();
            let mut written = Vec::new();
            loadout.write_stats(&mut written).unwrap();
            String::from_utf8(written).unwrap()
        };

        assert!(read("--backpack memory").contains("Loses everything"));
        assert!(read("--backpack postgres").contains("░ not measured"));
        assert!(read("--brain notes+").contains("███ Notes, search and review"));
    }

    #[test]
    fn no_stat_runs_off_its_scale() {
        for stat in Catalogue::read().unwrap().stats {
            for value in &stat.values {
                assert!(value.amount <= stat.max, "{}: {value:?}", stat.id);
            }
        }
    }

    #[test]
    fn a_chosen_part_replaces_the_default_and_the_other_slots_keep_theirs() {
        let catalogue = Catalogue::read().unwrap();
        let (loadout, _) = parse(&catalogue, &args("--brain notes --skin glass")).unwrap();

        let config: toml::Table = loadout.server_toml().parse().unwrap();

        assert_eq!(
            config["agents"]["assistant"]["memory"].as_str(),
            Some("notes")
        );
        assert_eq!(config["database"]["durability"].as_str(), Some("glass"));
        assert!(config["database"]["embedded"].is_str());
        assert_eq!(loadout.build_command(), None, "the released newt runs it");
        assert_eq!(
            loadout.notes.len(),
            1,
            "embedded with glass is worth a note"
        );
    }

    #[test]
    fn a_part_or_mod_from_a_crate_asks_for_a_build_with_its_features() {
        let catalogue = Catalogue::read().unwrap();
        let (loadout, _) = parse(
            &catalogue,
            &args("--mod clock --tail webhook --backpack redb"),
        )
        .unwrap();

        let pin = format!("git:{NEWT_GIT}#v{VERSION}");
        assert_eq!(
            loadout.build_command().unwrap(),
            format!(
                "newt build --features redb newt-mod-dead-letter-webhook={pin} newt-mod-clock={pin}"
            )
        );
    }

    #[test]
    fn only_a_feature_the_released_newt_lacks_asks_for_a_build() {
        let catalogue = Catalogue::read().unwrap();
        let command = |line: &str| parse(&catalogue, &args(line)).unwrap().0.build_command();

        assert_eq!(command("--backpack redb"), None);
        assert_eq!(
            command("--backpack sled").unwrap(),
            "newt build --features sled"
        );
    }

    #[test]
    fn a_loadout_that_cannot_work_is_refused() {
        let catalogue = Catalogue::read().unwrap();
        for line in [
            "--backpack memory --skin full",
            "--brain gigantic",
            "--wings two",
            "--mod jetpack",
            "--skin glass --skin full",
            "--skin",
            "glass",
        ] {
            assert!(parse(&catalogue, &args(line)).is_err(), "{line}");
        }
    }

    #[test]
    fn an_existing_config_is_never_overwritten() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("server.toml");
        std::fs::write(&path, "mine").unwrap();

        assert!(write_new(&path, "new").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine");
    }
}
