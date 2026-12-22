import { getEntry } from "astro:content";
import { z } from "astro/zod";
import cargoToml from "../../../../crates/newt/Cargo.toml?raw";

const env = z.record(z.string(), z.string()).default({});
const part = z.object({
  id: z.string(),
  title: z.string(),
  spec: z.string(),
  about: z.string(),
  config: z.record(z.string(), z.array(z.string())).default({}),
  env,
  features: z.array(z.string()).default([]),
  build: z.string().optional(),
});

const catalogueSchema = z.object({
  version: z.string(),
  prebuilt: z.array(z.string()),
  table: z.array(z.object({ name: z.string(), lines: z.array(z.string()).default([]), env })),
  slot: z.array(z.object({ id: z.string(), title: z.string(), about: z.string(), default: z.string(), part: z.array(part) })),
  mod: z.array(part),
  stat: z.array(
    z.object({
      id: z.string(),
      title: z.string(),
      about: z.string(),
      max: z.number(),
      unit: z.string().optional(),
      less_is_better: z.boolean().default(false),
      value: z.array(z.object({ parts: z.record(z.string(), z.string()), amount: z.number(), words: z.string().optional() })),
    }),
  ),
  rule: z.array(z.object({ parts: z.record(z.string(), z.string()), refuse: z.string().optional(), note: z.string().optional() })),
});

export type Part = z.infer<typeof part>;
export type Catalogue = z.infer<typeof catalogueSchema>;

const section = async (name: string) => (await getEntry("loadout", name))?.data;

export async function loadCatalogue(): Promise<Catalogue> {
  return catalogueSchema.parse({
    version: cargoToml.match(/^version = "(.+)"$/m)?.[1],
    prebuilt: await section("prebuilt"),
    table: await section("table"),
    slot: await section("slot"),
    mod: await section("mod"),
    stat: await section("stat"),
    rule: await section("rule"),
  });
}
