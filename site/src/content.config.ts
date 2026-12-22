import { defineCollection, z } from "astro:content";
import { file } from "astro/loaders";
import { docsLoader } from "@astrojs/starlight/loaders";
import { docsSchema } from "@astrojs/starlight/schema";
import { SLOTS } from "./data/slots";

export const collections = {
  docs: defineCollection({
    loader: docsLoader(),
    schema: docsSchema({ extend: z.object({ sourceFile: z.string().optional() }) }),
  }),
  loadout: defineCollection({
    loader: file("../crates/newt/loadout.toml"),
    schema: z.array(z.unknown()),
  }),
  mods: defineCollection({
    loader: file("src/data/mods.toml"),
    schema: z
      .object({
        summary: z.string(),
        slots: z.array(z.enum(SLOTS)).min(1),
        by: z.string(),
        source: z.string().url(),
        builtin: z.boolean().default(false),
        build: z.string().optional(),
        config: z.string().optional(),
        contract: z.array(z.enum(["storage"])).default([]),
      })
      .strict()
      .refine((entry) => entry.builtin || entry.build, { message: "a mod that is not built in needs a build line" }),
  }),
};
