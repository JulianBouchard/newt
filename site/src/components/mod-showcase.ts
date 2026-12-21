import { getCollection } from "astro:content";
import { SLOTS, SLOT_LABELS } from "../data/slots";

export async function showcaseMods(builtin: boolean) {
  const rank = (slots: string[]) => SLOTS.indexOf(slots[0] as (typeof SLOTS)[number]);
  return (await getCollection("mods"))
    .filter((entry) => entry.data.builtin === builtin)
    .sort((left, right) => rank(left.data.slots) - rank(right.data.slots) || left.id.localeCompare(right.id));
}

export async function showcaseMarkdown(builtin: boolean) {
  const fence = (lang: string, code: string) => `\`\`\`${lang}\n${code}\n\`\`\``;
  return (await showcaseMods(builtin))
    .map(({ id, data }) =>
      [
        `### [${id}](${data.source})`,
        `${data.summary} Slots: ${data.slots.map((slot) => SLOT_LABELS[slot]).join(", ")}.`,
        data.build && fence("sh", `newt build ${data.build}`),
        data.config && fence("toml", data.config.trim()),
      ]
        .filter(Boolean)
        .join("\n\n"),
    )
    .join("\n\n");
}
