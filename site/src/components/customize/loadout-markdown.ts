import { loadCatalogue, type Part } from "./catalogue";
import { defaultLoadout, readings, runCommands, serverToml, TARGETS } from "./loadout";

const fence = (lang: string, code: string) => `\`\`\`${lang}\n${code.trim()}\n\`\`\``;

function partMarkdown(flag: string, { id, title, about, config, env, build }: Part, isDefault = false) {
  const needs = [
    ...Object.entries(env).map(([name, explanation]) => `Needs \`${name}\`: ${explanation.replaceAll("<", "\\<")}.`),
    ...(build ? [`Built from source, with the mod \`${build}\`.`] : []),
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
    "Each part is a flag of `newt loadout`, which writes the `server.toml` for the parts you name: `newt loadout --brain notes --backpack redb --mod clock`.",
    ...slot.flatMap(({ id, title, about, part, default: chosen }) => [`## ${title}`, about, ...part.map((option) => partMarkdown(id, option, option.id === chosen))]),
    "## Mods on top",
    ...mod.map((part) => partMarkdown("mod", part)),
    "## Parts that affect each other",
    rule.map(({ parts, refuse, note }) => `- ${Object.entries(parts).map(([flag, id]) => `\`--${flag} ${id}\``).join(" with ")}${refuse ? " is refused" : ""}: ${refuse ?? note}`).join("\n"),
    "## The default newt",
    fence("toml", serverToml(catalogue, loadout)),
    stat.map(({ title, about }, index) => `- **${title}**: ${current[index].text}. ${about}`).join("\n"),
    ...TARGETS.flatMap(({ id, title }) => [`Run it on ${title}:`, fence("sh", runCommands(catalogue, loadout, id))]),
  ].join("\n\n");
}
