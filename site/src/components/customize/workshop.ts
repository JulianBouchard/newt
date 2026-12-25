import type { Catalogue } from "./catalogue";
import {
  binaryLabel,
  designation,
  environment,
  fromQuery,
  type Loadout,
  loadoutCommand,
  readings,
  runCommands,
  serverToml,
  TARGETS,
  toQuery,
  verdict,
} from "./loadout";

class NewtWorkshop extends HTMLElement {
  private catalogue!: Catalogue;
  private form!: HTMLFormElement;

  connectedCallback() {
    this.catalogue = JSON.parse(this.querySelector('script[type="application/json"]')!.textContent!);
    this.form = this.querySelector("form")!;
    if (location.search) {
      this.choose(fromQuery(this.catalogue, location.search));
      this.render();
    }
    this.form.addEventListener("change", ({ target }) => {
      this.dataset.changed = (target as HTMLElement).closest("fieldset")!.id.replace("choose-", "");
      const query = toQuery(this.catalogue, this.loadout());
      history.replaceState(history.state, "", query ? `?${query}` : location.pathname);
      this.render();
    });
    for (const button of this.querySelectorAll<HTMLButtonElement>("[data-copy]")) {
      const label = button.textContent!;
      button.addEventListener("click", () => this.copy(button, label));
    }
    this.querySelector("[data-download]")!.addEventListener("click", () => this.download());
  }

  private loadout(): Loadout {
    const chosen = new FormData(this.form);
    return {
      slots: Object.fromEntries(this.catalogue.slot.map(({ id }) => [id, String(chosen.get(id))])),
      mods: chosen.getAll("mod").map(String),
    };
  }

  private choose({ slots, mods }: Loadout) {
    for (const input of this.form.querySelectorAll("input")) {
      input.checked = input.type === "radio" ? slots[input.name] === input.value : mods.includes(input.value);
    }
  }

  private output(name: string) {
    return this.querySelector(`[data-output="${name}"]`)!;
  }

  private render() {
    const loadout = this.loadout();
    const { refused, text } = verdict(this.catalogue, loadout);
    this.toggleAttribute("data-refused", refused);
    this.querySelector('.verdict [role="status"]')!.textContent = text;
    this.output("designation").textContent = designation(this.catalogue, loadout);
    this.output("binary").textContent = binaryLabel(this.catalogue, loadout);
    this.renderStats(loadout);
    if (refused) return;
    this.output("toml").textContent = serverToml(this.catalogue, loadout);
    this.output("cli").textContent = loadoutCommand(this.catalogue, loadout);
    for (const { id } of TARGETS) this.output(id).textContent = runCommands(this.catalogue, loadout, id);
    this.querySelector("[data-environment]")!.replaceChildren(
      ...environment(this.catalogue, loadout).map(([name, explanation]) => {
        const [row, term, description] = ["div", "dt", "dd"].map((tag) => document.createElement(tag));
        term.textContent = name;
        description.textContent = explanation;
        row.append(term, description);
        return row;
      }),
    );
  }

  private renderStats(loadout: Loadout) {
    for (const { id, share, text } of readings(this.catalogue, loadout)) {
      const row = this.querySelector(`[data-stat="${id}"]`)!;
      row.toggleAttribute("data-unmeasured", share === undefined);
      row.querySelector<HTMLElement>(".level")!.style.setProperty("--share", String(share ?? 0));
      row.querySelector("[data-reading]")!.textContent = text;
    }
  }

  private textToCopy(name: string): string {
    if (name === "link") return location.href.split("#")[0];
    if (name === "commands") return this.textToCopy(this.querySelector<HTMLInputElement>("[name=target]:checked")!.value);
    return this.output(name).textContent!;
  }

  private async copy(button: HTMLButtonElement, label: string) {
    const outcome = await navigator.clipboard.writeText(this.textToCopy(button.dataset.copy!)).then(
      () => "Copied",
      () => "Copy failed",
    );
    const announcement = this.querySelector("[data-announcement]")!;
    button.textContent = announcement.textContent = outcome;
    setTimeout(() => {
      button.textContent = label;
      announcement.textContent = "";
    }, 1500);
  }

  private download() {
    const url = URL.createObjectURL(new Blob([this.output("toml").textContent!], { type: "application/toml" }));
    Object.assign(document.createElement("a"), { href: url, download: "server.toml" }).click();
    URL.revokeObjectURL(url);
  }
}

customElements.define("newt-workshop", NewtWorkshop);
