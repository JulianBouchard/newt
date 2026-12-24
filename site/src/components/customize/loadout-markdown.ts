import { loadCatalogue, type Part } from "./catalogue";
import { defaultLoadout, readings, runCommands, serverToml, TARGETS } from "./loadout";

const fence = (lang: string, code: string) => `\`\`\`${lang}\n${code.trim()}\n\`\`\``;

function partMarkdown(flag: string, { id, title, about, config, env, build }: Part, isDefault = false) {
  const needs = [
    ...Object.entries(env).map(([name, explanation]) => `Needs \`${name}\`: ${explanation.replaceAll("<", "\\<")}.`),
    ...(build ? [`You build newt yourself, with the mod \`${build}\`.`] : []),
  ];
  const toml = Object.entries(config).map(([table, lines]) => `[${table}]\n${lines.join("\n")}`);
  return [`**${title}** (\`--${flag} ${id}\`${isDefault ? ", the default" : ""}): ${[about, ...needs].join(" ")}`, ...toml.map((table) => fence("toml", table))].join("\n\n");
}

export async function loadoutMarkdown() {
  const catalogue = await loadCatalogue();
  const loadout = defaultLoadout(catalogue);
  const { slot, mod, stat, rule } = catalogue;
  const current = readings(catalogue, loadout);
  return [
    "Each part is a flag of `newt loadout`, which writes the `server.toml` for you: `newt loadout --brain notes --backpack redb --mod clock`. Anything you leave out gets its default.",
    ...slot.flatMap(({ id, title, about, part, default: chosen }) => [`## ${title}`, about, ...part.map((option) => partMarkdown(id, option, option.id === chosen))]),
    "## Mods",
    ...mod.map((part) => partMarkdown("mod", part)),
    "## Combinations to know about",
    rule.map(({ parts, refuse, note }) => `- ${Object.entries(parts).map(([flag, id]) => `\`--${flag} ${id}\``).join(" with ")}${refuse ? " don't go together" : ""}: ${refuse ?? note}`).join("\n"),
    "## The default newt",
    fence("toml", serverToml(catalogue, loadout)),
    stat.map(({ title, about }, index) => `- **${title}**: ${current[index].text}. ${about}`).join("\n"),
    ...TARGETS.flatMap(({ id, title }) => [`Run it on ${title}:`, fence("sh", runCommands(catalogue, loadout, id))]),
  ].join("\n\n");
}
