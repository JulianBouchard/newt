import type { Catalogue, Part } from "./catalogue";

export interface Loadout {
  slots: Record<string, string>;
  mods: string[];
}

const REPOSITORY = "https://github.com/JulianBouchard/newt";

export const TARGETS = [
  { id: "x86_64-unknown-linux-gnu", title: "Linux, x86-64" },
  { id: "aarch64-apple-darwin", title: "macOS, Apple silicon" },
];

export function defaultLoadout({ slot }: Catalogue): Loadout {
  return { slots: Object.fromEntries(slot.map(({ id, default: part }) => [id, part])), mods: [] };
}

function chosenParts({ slot, mod }: Catalogue, loadout: Loadout): Part[] {
  return [
    ...slot.map(({ id, part }) => part.find((candidate) => candidate.id === loadout.slots[id])!),
    ...mod.filter(({ id }) => loadout.mods.includes(id)),
  ];
}

export function serverToml(catalogue: Catalogue, loadout: Loadout): string {
  const parts = chosenParts(catalogue, loadout);
  const tables = new Map(catalogue.table.map(({ name, lines }) => [name, [...lines]]));
  for (const { config } of parts) {
    for (const [name, lines] of Object.entries(config)) tables.set(name, [...(tables.get(name) ?? []), ...lines]);
  }
  return [...tables]
    .filter(([, lines]) => lines.length > 0)
    .map(([name, lines]) => `[${name}]\n${lines.join("\n")}\n`)
    .join("\n");
}

export function buildCommand(catalogue: Catalogue, loadout: Loadout): string | undefined {
  const parts = chosenParts(catalogue, loadout);
  const sources = parts.flatMap(({ build }) => (build ? [`${build}=git:${REPOSITORY}#v${catalogue.version}`] : []));
  const features = parts.flatMap((part) => part.features);
  if (sources.length === 0 && features.every((feature) => catalogue.prebuilt.includes(feature))) return undefined;
  return ["newt build", ...(features.length ? [`--features ${features.join(",")}`] : []), ...sources].join(" ");
}

export function environment(catalogue: Catalogue, loadout: Loadout): [name: string, explanation: string][] {
  return Object.entries(Object.assign({}, ...[...catalogue.table, ...chosenParts(catalogue, loadout)].map(({ env }) => env)));
}

export function runCommands(catalogue: Catalogue, loadout: Loadout, target: string): string {
  const release = `newt-v${catalogue.version}-${target}`;
  const build = buildCommand(catalogue, loadout);
  return [
    `curl -fsSL ${REPOSITORY}/releases/download/v${catalogue.version}/${release}.tar.gz | tar xz`,
    `export PATH="$PWD/${release}:$PATH"`,
    ...(build ? [build] : []),
    ...environment(catalogue, loadout).map(([name]) => `export ${name}='...'`),
    build ? "./newt" : "newt",
  ].join("\n");
}

function changedSlots({ slot }: Catalogue, { slots }: Loadout): [slot: string, part: string][] {
  return slot.filter(({ id, default: part }) => slots[id] !== part).map(({ id }) => [id, slots[id]]);
}

function modsInOrder({ mod }: Catalogue, { mods }: Loadout): string[] {
  return mod.map(({ id }) => id).filter((id) => mods.includes(id));
}

export function loadoutCommand(catalogue: Catalogue, loadout: Loadout): string {
  const flags = [...changedSlots(catalogue, loadout), ...modsInOrder(catalogue, loadout).map((id) => ["mod", id])];
  return ["newt loadout", ...flags.map(([flag, part]) => `--${flag} ${part}`)].join(" ");
}

export function toQuery(catalogue: Catalogue, loadout: Loadout): string {
  const mods = modsInOrder(catalogue, loadout).map((id) => ["mod", id]);
  return new URLSearchParams([...changedSlots(catalogue, loadout), ...mods]).toString();
}

export function fromQuery(catalogue: Catalogue, query: string): Loadout {
  const params = new URLSearchParams(query);
  const loadout = defaultLoadout(catalogue);
  for (const { id, part } of catalogue.slot) {
    const asked = params.get(id);
    if (part.some((candidate) => candidate.id === asked)) loadout.slots[id] = asked!;
  }
  loadout.mods = params.getAll("mod").filter((id) => catalogue.mod.some((mod) => mod.id === id));
  return loadout;
}

function holds(parts: Record<string, string>, { slots }: Loadout): boolean {
  return Object.entries(parts).every(([slot, part]) => slots[slot] === part);
}

export interface Reading {
  id: string;
  share?: number;
  text: string;
}

export function readings({ stat }: Catalogue, loadout: Loadout): Reading[] {
  return stat.map(({ id, max, unit, less_is_better, value }) => {
    const found = value.find(({ parts }) => holds(parts, loadout));
    if (!found) return { id, text: "not measured" };
    const amount = `${found.amount.toLocaleString("en")} ${unit}${less_is_better ? ", lower is better" : ""}`;
    return { id, share: found.amount / max, text: found.words ?? amount };
  });
}

export function designation({ slot, mod }: Catalogue, { slots, mods }: Loadout): string {
  const digits = slot.map(({ id, part }) => part.findIndex((option) => option.id === slots[id]) + 1).join("");
  const suffix = mod.flatMap(({ id }, index) => (mods.includes(id) ? index + 1 : [])).join("");
  return `N-${digits}${suffix && `/${suffix}`}`;
}

export function binaryLabel(catalogue: Catalogue, loadout: Loadout): string {
  return buildCommand(catalogue, loadout) ? "SOURCE BUILD" : "PREBUILT";
}

export function verdict(catalogue: Catalogue, loadout: Loadout): { refused: boolean; text: string } {
  const rules = catalogue.rule.filter(({ parts }) => holds(parts, loadout));
  const refusals = rules.flatMap(({ refuse }) => refuse ?? []);
  if (refusals.length) return { refused: true, text: refusals.join(" ") };
  const binary = buildCommand(catalogue, loadout) ? "You build this one yourself, with cargo and git." : "The ready-made newt runs this, nothing to build.";
  return { refused: false, text: [binary, ...rules.flatMap(({ note }) => note ?? [])].join(" ") };
}
