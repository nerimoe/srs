// What a page of srs needs to follow and press what is on the bus: /ui/srs.js
//
//   import { bus, onLang } from "/ui/srs.js";
//   bus.watch("chusan.ir1", (state) => ...);  // now, and whenever it changes
//   bus.press("chusan.ir1", 1); bus.release("chusan.ir1");
//
// Whatever a page presses is let go of when the page is gone.

const PICKED = "srs.language";
let told = null;
const langListeners = new Set();
const known = (l) => (["en", "zh", "ja"].includes(l) ? l : null);

/** The language of the page: the one picked, else that of srs, else that of the browser. */
export function lang() {
  return known(localStorage.getItem(PICKED)) ?? known(told) ?? known(navigator.language.slice(0, 2)) ?? "en";
}

/** Runs `f` now and whenever the language changes. */
export function onLang(f) {
  langListeners.add(f);
  f(lang());
}

function langChanged() {
  document.documentElement.lang = lang();
  for (const f of langListeners) f(lang());
}

export function pickLang(l) {
  localStorage.setItem(PICKED, l);
  langChanged();
}

addEventListener("storage", (e) => { if (e.key === PICKED) langChanged(); });

/** The text in the language of the page, of `{ en: "..." }` or `{ en: { name, doc } }`. */
export function say(texts, part = "name") {
  const of = (l) => { const t = texts?.[l]; return typeof t === "string" ? t : t?.[part]; };
  return of(lang()) || of("en") || Object.keys(texts ?? {}).map(of).find(Boolean) || "";
}

/** `words({ save: ["Save", "保存", "保存"] })` gives a function: `t("save")`. In en, zh and ja. */
export function words(table) {
  return (key) => table[key][{ en: 0, zh: 1, ja: 2 }[lang()]];
}

/** Makes an element: `el("p", { class: "muted", onclick: f }, "text", child)`. */
export function el(tag, props = {}, ...children) {
  const node = document.createElement(tag);
  for (const [name, value] of Object.entries(props)) {
    if (value === undefined || value === null || value === false) continue;
    if (name.startsWith("on")) node.addEventListener(name.slice(2), value);
    else if (name === "value" || name === "checked") node[name] = value;
    else node.setAttribute(name, value === true ? "" : value);
  }
  node.append(...children.filter((c) => c !== null && c !== undefined));
  return node;
}

export function svg(tag, props = {}) {
  const node = document.createElementNS("http://www.w3.org/2000/svg", tag);
  for (const [k, v] of Object.entries(props)) node.setAttribute(k, v);
  return node;
}

/**
 * A drawing of the state `panels` of `webui` as an SVG: `{ root, parts }`, with a part
 * `{ shape, node, text, middle }` for each of its shapes. `text` is what is written on it, if
 * anything, and `write(part, words)` writes on it.
 */
export function sketch(panel) {
  const root = svg("svg", { viewBox: `0 0 ${panel.size[0]} ${panel.size[1]}`, role: "group" });
  const parts = panel.shapes.map((shape) => {
    const { rect, circle, path } = shape;
    const node = path ? svg("path", { d: path })
      : circle ? svg("circle", { cx: circle[0], cy: circle[1], r: circle[2] })
      : svg("rect", { x: rect[0], y: rect[1], width: rect[2], height: rect[3], rx: shape.round ?? 2 });
    node.classList.add("shape");
    root.append(node);
    const middle = shape.middle ?? circle ?? (rect ? [rect[0] + rect[2] / 2, rect[1] + rect[3] / 2] : [0, 0]);
    return { shape, node, middle, text: null };
  });
  const write = (part, words) => {
    if (!part.text) {
      part.text = svg("text", { x: part.middle[0], y: part.middle[1] });
      root.append(part.text);
    }
    part.text.textContent = words;
  };
  for (const part of parts) if (part.shape.label) write(part, part.shape.label);
  return { root, parts, write };
}

/** What plugins have declared in a state, one `<id> <JSON>` per line: `[{ id, plugin, ... }]`. */
export function declared(state) {
  const all = new Map();
  for (const { plugin, data } of state.sources.values()) {
    for (const line of (data.text ?? "").split("\n").filter(Boolean)) {
      const at = line.indexOf(" ");
      try {
        all.set(line.slice(0, at), { ...JSON.parse(line.slice(at)), id: line.slice(0, at), plugin });
      } catch {
        console.warn("srs: cannot be read:", line);
      }
    }
  }
  return [...all.values()].sort((a, b) => (a.order ?? 0) - (b.order ?? 0) || a.id.localeCompare(b.id));
}

class Bus {
  /** `{ seq, services, members, connections, listeners }`, see /api/graph. */
  graph = { seq: 0, services: [], members: [], connections: [], listeners: [] };
  connected = false;
  #socket = null;
  #states = new Map();
  #graphListeners = new Set();
  #statusListeners = new Set();
  #members = new Map();
  #fetching = false;
  #again = false;
  #wait = 250;

  constructor() {
    this.#connect();
  }

  /** What is known of a state: `{ value, sources }`, each source with `plugin`, `label`, `data`. */
  state(id) {
    return this.#states.get(id) ?? { value: null, event: null, sources: new Map() };
  }

  /** Runs `f` with the state now and whenever it changes. `event` is what was set just now. */
  watch(id, f) {
    let state = this.#states.get(id);
    if (!state) {
      state = { value: null, event: null, sources: new Map(), listeners: new Set() };
      this.#states.set(id, state);
      this.#send({ op: "subscribe", ids: [id], replay: true });
    }
    if (!state.listeners.has(f)) {
      state.listeners.add(f);
      f(state);
    }
  }

  /** Runs `f` now and whenever plugins, states or connections come or go. */
  onGraph(f) {
    this.#graphListeners.add(f);
    f(this.graph);
  }

  onStatus(f) {
    this.#statusListeners.add(f);
    f(this.connected);
  }

  member(id) {
    return this.#members.get(id);
  }

  /** The state that `id` leads to in the end. */
  root(id) {
    for (let n = 0; n < 16; n++) {
      const target = this.#members.get(id)?.ref_target;
      if (!target) break;
      id = `${target.service}.${target.member}`;
    }
    return id;
  }

  press(id, value, label = "page") {
    this.#send({ op: "set", id, label, ...(value === undefined ? {} : { value }) });
  }

  release(id, label = "page") {
    this.#send({ op: "release", id, label });
  }

  #send(message) {
    if (this.#socket?.readyState === WebSocket.OPEN) this.#socket.send(JSON.stringify(message));
  }

  #status(connected) {
    this.connected = connected;
    for (const f of this.#statusListeners) f(connected);
  }

  #connect() {
    const socket = new WebSocket(`${location.protocol === "https:" ? "wss" : "ws"}://${location.host}/api/ws`);
    this.#socket = socket;
    socket.onopen = () => {
      this.#wait = 250;
      for (const state of this.#states.values()) this.#forget(state);
      const ids = [...this.#states.keys()];
      if (ids.length) this.#send({ op: "subscribe", ids, replay: true });
      this.#status(true);
      this.#fetchGraph();
    };
    socket.onmessage = (e) => this.#heard(JSON.parse(e.data));
    socket.onclose = () => {
      this.#status(false);
      setTimeout(() => this.#connect(), this.#wait);
      this.#wait = Math.min(this.#wait * 2, 5000);
    };
  }

  #heard(message) {
    if (message.type === "topology") return void this.#fetchGraph();
    if (message.type === "error") return void console.warn("srs:", message.error);
    if (message.type !== "state") return;
    const state = this.#states.get(message.id);
    if (!state) return;
    const { conn, plugin_name: plugin, label } = message.source;
    if (message.data) state.sources.set(conn, { plugin, label, data: message.data });
    else state.sources.delete(conn);
    state.value = message.value;
    state.event = message.data;
    for (const f of state.listeners) f(state);
  }

  #forget(state) {
    if (!state.value && !state.sources.size) return;
    state.value = null;
    state.event = null;
    state.sources.clear();
    for (const f of state.listeners) f(state);
  }

  async #fetchGraph() {
    if (this.#fetching) return void (this.#again = true);
    this.#fetching = true;
    try {
      do {
        this.#again = false;
        const graph = await (await fetch("/api/graph")).json();
        const before = this.#members;
        this.graph = graph;
        this.#members = new Map(graph.members.map((m) => [m.id, m]));
        // Of a state that has come since, nobody tells what it has now unless asked.
        for (const [id, state] of this.#states) {
          if (!before.size || before.has(id) === this.#members.has(id)) continue;
          this.#forget(state);
          if (!this.#members.has(id)) continue;
          this.#send({ op: "unsubscribe", ids: [id] });
          this.#send({ op: "subscribe", ids: [id], replay: true });
        }
        for (const f of this.#graphListeners) f(graph);
        await new Promise((done) => setTimeout(done, 100));
      } while (this.#again);
    } catch {
      // srs is gone; it is asked again once it is back.
    } finally {
      this.#fetching = false;
    }
  }
}

export const bus = new Bus();

bus.watch("srs.language", ({ value }) => {
  const now = value?.text ?? null;
  if (now && now !== told) {
    told = now;
    langChanged();
  }
});
langChanged();
