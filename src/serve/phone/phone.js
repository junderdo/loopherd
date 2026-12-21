"use strict";

const TOKEN = "loopherd-token";
const DEVICE = "loopherd-device";
const OPEN = "loopherd-open";
const OPEN_BY_DEFAULT = { herd: true, timeline: false };
const ANSWER_WAIT_MS = 10 * 60 * 1000;
const main = document.getElementById("main");
const drafts = {};
let writes = 0;
const writer = Array.from(crypto.getRandomValues(new Uint8Array(4)), (b) => b.toString(16).padStart(2, "0")).join("");

function el(tag, props, ...children) {
  const node = document.createElement(tag);
  Object.assign(node, props || {});
  for (const child of children.flat()) {
    if (child !== null && child !== undefined) node.append(child);
  }
  return node;
}

function sleep(ms) {
  return new Promise((done) => setTimeout(done, ms));
}

function toast(text, failed) {
  const box = document.getElementById("toast");
  box.textContent = text;
  box.className = failed ? "failed" : "";
  box.hidden = false;
  clearTimeout(toast.timer);
  toast.timer = setTimeout(() => (box.hidden = true), failed ? 12000 : 6000);
}

class Unauthorized extends Error {}

function unpaired(why) {
  main.replaceChildren(
    el("p", { textContent: why || "This browser isn't paired with the authority." }),
    el("p", { className: "muted", textContent: "On the host, run `loopherd authority pair` and scan the QR it prints." }),
  );
}

function pairing(code) {
  const device = el("input", { value: "phone", autocapitalize: "off", spellcheck: false });
  const form = el("form", {}, el("label", { textContent: "Name this phone" }), device, el("button", { className: "primary", textContent: "Pair" }));
  form.onsubmit = async (event) => {
    event.preventDefault();
    const reply = await fetch("/v1/pair", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ code, device: device.value.trim() }),
    });
    const json = await reply.json().catch(() => ({}));
    if (!reply.ok) return toast(json.message || "pairing failed", true);
    localStorage.setItem(TOKEN, json.token);
    localStorage.setItem(DEVICE, json.device);
    history.replaceState(null, "", "/phone");
    follow();
  };
  main.replaceChildren(
    el("p", { textContent: "Check that the certificate your browser warned about has the fingerprint `pair` printed." }),
    form,
  );
}

class Refused extends Error {}

async function api(method, path, body) {
  const headers = { Authorization: "Bearer " + localStorage.getItem(TOKEN) };
  const init = { method, headers, cache: "no-store" };
  if (body !== undefined) {
    headers["Content-Type"] = "application/json";
    init.body = JSON.stringify(body);
  }
  const reply = await fetch(path, init);
  const json = await reply.json().catch(() => ({}));
  if (reply.status === 401) {
    localStorage.removeItem(TOKEN);
    throw new Unauthorized(json.message || "unauthorized");
  }
  if (!reply.ok) throw new Refused(json.message || "HTTP " + reply.status);
  return json;
}

// A network failure may or may not have landed the write, so it is sent again under the same ID, which the authority applies once.
async function write(path, body) {
  for (let tries = 1; ; tries++) {
    try {
      return await api("POST", path, body);
    } catch (error) {
      if (error instanceof Unauthorized || error instanceof Refused || tries >= 3) throw error;
      await sleep(1000 * tries);
    }
  }
}

async function send(herd, request, what) {
  const device = localStorage.getItem(DEVICE) || "phone";
  const write_id = `${device}-${writer}-${++writes}`;
  const requests = `/v1/phone/herds/${encodeURIComponent(herd)}/requests`;
  try {
    toast(`${what}: sent, waiting for the host…`);
    const { seq } = await write(requests, { write_id, request });
    const until = Date.now() + ANSWER_WAIT_MS;
    while (Date.now() < until) {
      try {
        const { done } = await api("GET", `${requests}/${seq}`);
        if (done) return toast(`${what}: ${done.message || "done"}`, done.code !== 0);
      } catch (error) {
        if (error instanceof Unauthorized || error instanceof Refused) throw error;
        await sleep(2000);
      }
    }
    toast(`${what}: no answer in 10 minutes; it still runs once`, true);
  } catch (error) {
    if (error instanceof Unauthorized) return unpaired(error.message);
    toast(`${what}: ${error.message}`, true);
  }
}

function textForm(key, placeholder, label, submit) {
  const text = el("textarea", { rows: 2, placeholder, value: drafts[key] || "" });
  text.dataset.key = key;
  text.oninput = () => (drafts[key] = text.value);
  const form = el("form", {}, text, el("button", { className: "primary", textContent: label }));
  form.onsubmit = (event) => {
    event.preventDefault();
    if (!text.value.trim()) return;
    submit(text.value);
    delete drafts[key];
    text.value = "";
  };
  return form;
}

function savedOpen() {
  try {
    return JSON.parse(localStorage.getItem(OPEN)) || {};
  } catch {
    return {};
  }
}

function saveOpen(herd, part, open) {
  const saved = savedOpen();
  saved[herd] = { ...saved[herd], [part]: open };
  try {
    localStorage.setItem(OPEN, JSON.stringify(saved));
  } catch {
    // Remembering is optional: with storage full or blocked, the tap still opens or closes the herd.
  }
}

function collapsible(herd, part, summary, ...body) {
  const node = el("details", { className: part, open: savedOpen()[herd]?.[part] ?? OPEN_BY_DEFAULT[part] }, summary, ...body);
  // A click runs before the browser flips `open`; the later toggle event also fires for a newly built open <details>.
  summary.onclick = () => saveOpen(herd, part, !node.open);
  return node;
}

function memberView(herd, member) {
  const tell = (what) => (text) => send(herd, { verb: "tell", member: member.name, text }, `${what} ${member.name}`);
  return el(
    "div",
    { className: "member" },
    el(
      "div",
      { className: "row spread" },
      el("strong", { textContent: member.name }),
      el("span", { className: "row" },
        el("span", { className: "badge " + (member.state || ""), textContent: member.state || "unknown" }),
        el("span", { className: "muted", textContent: member.host ? `on ${member.host}` : "on the host" })),
    ),
    member.question
      ? [
          el("div", { className: "question", textContent: member.question }),
          textForm(`answer:${herd}:${member.name}`, "Your answer", "Answer", tell("answer")),
        ]
      : el("details", { className: "tell" }, el("summary", { className: "muted", textContent: "Tell" }),
          textForm(`tell:${herd}:${member.name}`, `Message for ${member.name}`, "Tell", tell("tell"))),
  );
}

function herdView(herd) {
  const paused = herd.paused;
  const queue = herd.queue;
  const members = herd.members;
  const toggle = paused
    ? el("button", { textContent: "Resume", onclick: () => send(herd.name, { verb: "resume" }, `resume ${herd.name}`) })
    : el("button", {
        textContent: "Pause",
        onclick: () => {
          const reason = prompt(`Pause ${herd.name}: why? (optional)`);
          if (reason === null) return;
          send(herd.name, { verb: "pause", reason: reason.trim() || null }, `pause ${herd.name}`);
        },
      });
  const feed = el("button", {
    className: "primary",
    textContent: "Feed",
    disabled: !!paused,
    onclick: () => send(herd.name, { verb: "feed", dry_run: false, ready_timeout: 60 }, `feed ${herd.name}`),
  });
  const slots = queue.max === null ? "" : `${members.length} of ${queue.max} slots`;
  const templates = queue.templates.length ? `queue: ${queue.templates.join(", ")}` : "no queue";
  const heading = el(
    "summary",
    {},
    el("h2", { textContent: herd.name }),
    el("span", { className: "muted", textContent: `${members.length} ${members.length === 1 ? "member" : "members"}` }),
    paused ? el("span", { className: "badge paused", textContent: "paused" + (paused.reason ? `: ${paused.reason}` : "") }) : null,
    members.some((m) => m.question) ? el("span", { className: "badge blocked", textContent: "question waiting" }) : null,
  );
  return collapsible(herd.name, "herd", heading,
    el("div", { className: "muted", textContent: [templates, slots].filter(Boolean).join(" · ") }),
    el("div", { className: "row" }, feed, toggle),
    el("h3", { textContent: "Members" }),
    members.length ? members.map((m) => memberView(herd.name, m)) : el("div", { className: "muted", textContent: "none" }),
    collapsible(herd.name, "timeline", el("summary", {}, el("h3", { textContent: "Mailbox" })),
      herd.mailbox.length
        ? herd.mailbox.map((entry) =>
            el("div", { className: "entry" },
              el("span", { className: "muted", textContent: `${String(entry.at ?? "").slice(5, 16).replace("T", " ")} ${entry.member} ${entry.kind} ` }),
              String(entry.text ?? "")))
        : el("div", { className: "muted", textContent: "empty" })),
  );
}

function render(herds) {
  const focused = document.activeElement && document.activeElement.dataset ? document.activeElement.dataset.key : null;
  const open = new Set(Array.from(main.querySelectorAll("details.tell[open] textarea"), (t) => t.dataset.key));
  main.replaceChildren(...(herds.length ? herds.map(herdView) : [el("p", { textContent: "No herds on this authority." })]));
  for (const text of main.querySelectorAll("textarea")) {
    if (open.has(text.dataset.key)) text.closest("details.tell").open = true;
    if (text.dataset.key === focused) text.focus();
  }
}

async function follow() {
  const live = document.getElementById("live");
  let since = null;
  let shown = null;
  while (localStorage.getItem(TOKEN)) {
    try {
      const query = since === null ? "" : "?since=" + encodeURIComponent(since);
      const state = await api("GET", "/v1/phone/state" + query);
      since = state.version;
      const view = JSON.stringify(state.herds);
      if (view !== shown) {
        shown = view;
        render(state.herds);
      }
      live.textContent = "live";
    } catch (error) {
      if (error instanceof Unauthorized) return unpaired("This browser's pairing was revoked.");
      live.textContent = "reconnecting…";
      await sleep(2000);
    }
  }
  unpaired();
}

async function alreadyPaired() {
  if (!localStorage.getItem(TOKEN)) return false;
  try {
    await api("GET", "/v1/phone/state");
    return true;
  } catch {
    return false;
  }
}

async function start() {
  const code = new URLSearchParams(location.hash.slice(1)).get("code");
  if (code && !(await alreadyPaired())) return pairing(code);
  if (code) {
    history.replaceState(null, "", "/phone");
    toast(`This phone is already paired as ${localStorage.getItem(DEVICE) || "phone"}`);
  }
  if (localStorage.getItem(TOKEN)) follow();
  else unpaired();
}

start();
