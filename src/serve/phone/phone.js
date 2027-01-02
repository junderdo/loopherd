"use strict";

const TOKEN = "loopherd-token";
const DEVICE = "loopherd-device";
const OPEN = "loopherd-open";
const DRAFTS = "loopherd-drafts";
const ABOUT = "loopherd-about";
const SEEN = "loopherd-seen";
const OPEN_BY_DEFAULT = { herd: true, timeline: false, messages: true };
const MAX_MESSAGE = 4000;
const SHOWN_ENTRIES = 50;
const QUOTED_CHARS = 60;
const UNREAD_AFTER_MS = 5 * 60 * 1000;
const AGE_EVERY_MS = 15 * 1000;
let hostAheadMs = 0;
const ANSWER_WAIT_MS = 10 * 60 * 1000;
const PAIRING_CHECK_MS = 10 * 1000;
const main = document.getElementById("main");
const drafts = saved(DRAFTS);
// The last reply this phone has shown of each herd, by its `reached` and `seq`, stored as `at` and `seq`: a herd re-created under the same name counts `seq` from 1 again.
const seen = saved(SEEN);
let threads = new Map();
const sending = new Set();
let shownQuestions = new Map();
const RENDER_AFTER_BLUR_MS = 300;
let deferred = null;
// The herds as last told, shown or deferred.
let latest = [];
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

function saved(name) {
  try {
    return JSON.parse(localStorage.getItem(name)) || {};
  } catch {
    return {};
  }
}

function save(name, value) {
  try {
    localStorage.setItem(name, JSON.stringify(value));
  } catch {
    // Remembering is optional: with storage full or blocked, the page still works until it is closed.
  }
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
  deferred = null;
  main.replaceChildren(
    el("p", { textContent: why || "This browser isn't paired with the authority." }),
    el("p", { className: "muted", textContent: "On the host, run `loopherd authority pair` and scan the QR it prints." }),
  );
}

function uncheckedPairing() {
  return el(
    "div",
    { className: "question" },
    el("p", { textContent: `This phone's pairing as ${deviceName()} couldn't be checked: the authority didn't answer as expected. It may still be good, so check again before pairing under a new name.` }),
    el("button", { type: "button", textContent: "Check again", onclick: start }),
  );
}

function pairing(code, unchecked) {
  const device = el("input", { value: "phone", autocapitalize: "off", spellcheck: false });
  const form = el("form", {}, el("label", { textContent: "Name this phone" }), device, el("button", { className: "primary", textContent: "Pair" }));
  form.onsubmit = async (event) => {
    event.preventDefault();
    const reply = await fetch("/v1/pair", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ code, device: device.value.trim(), phone: true }),
    });
    const json = await reply.json().catch(() => ({}));
    if (!reply.ok) return toast(json.message || "pairing failed", true);
    localStorage.setItem(TOKEN, json.token);
    localStorage.setItem(DEVICE, json.device);
    history.replaceState(null, "", "/phone");
    follow();
  };
  const certificate = el("p", { textContent: "Check that the certificate your browser warned about has the fingerprint `pair` printed." });
  main.replaceChildren(...[unchecked ? uncheckedPairing() : null, certificate, form].filter(Boolean));
}

class Refused extends Error {
  constructor(message, status, code) {
    super(message);
    Object.assign(this, { status, code });
  }
}

async function api(method, path, body, signal) {
  const headers = { Authorization: "Bearer " + localStorage.getItem(TOKEN) };
  const init = { method, headers, cache: "no-store", signal };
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
  // Aborted while its body was read, a reply says nothing of what was asked.
  signal?.throwIfAborted();
  if (!reply.ok) throw new Refused(json.message || "HTTP " + reply.status, reply.status, json.code);
  return json;
}

// The authority gives these only for a write its log doesn't hold.
const LACKS_WRITE = ["unknown_herd", "host_not_connected"];

// Whether a write that failed with `error` may be in the log all the same; `triedBefore`, an earlier try of it got no reply.
function mayHaveLanded(error, triedBefore) {
  if (LACKS_WRITE.includes(error.code)) return false;
  const refused = error instanceof Unauthorized || (error instanceof Refused && error.status < 500);
  return triedBefore || !refused;
}

// A network failure may or may not have landed the write, so it is sent again under the same ID, which the authority applies once.
async function write(path, body, triedBefore) {
  for (let tries = 1; ; tries++) {
    try {
      return await api("POST", path, body);
    } catch (error) {
      if (error instanceof Unauthorized || error instanceof Refused || tries >= 3) {
        error.mayHaveLanded = mayHaveLanded(error, triedBefore || tries > 1);
        throw error;
      }
      await sleep(1000 * tries);
    }
  }
}

function deviceName() {
  return localStorage.getItem(DEVICE) || "phone";
}

function newWriteId() {
  return `${deviceName()}-${writer}-${++writes}`;
}

function requestsPath(herd) {
  return `/v1/phone/herds/${encodeURIComponent(herd)}/requests`;
}

function sendFailed(error, what) {
  if (error instanceof Unauthorized) unpaired(error.message);
  else toast(`${what}: ${error.message}`, true);
}

async function showAnswer(herd, seq, what) {
  const until = Date.now() + ANSWER_WAIT_MS;
  while (Date.now() < until) {
    try {
      const { done } = await api("GET", `${requestsPath(herd)}/${seq}`);
      if (done) return toast(`${what}: ${done.message || "done"}`, done.code !== 0);
    } catch (error) {
      if (error instanceof Unauthorized || error instanceof Refused) return sendFailed(error, what);
      await sleep(2000);
    }
  }
  toast(`${what}: no answer in 10 minutes; it still runs once`, true);
}

// Resolves once the authority has the request or has failed to take it, saying which; the host's answer comes later as a toast.
// `onNotStored` runs if the herd's log surely lacks it; `triedBefore`, an earlier send of it there may have landed.
async function send(herd, request, what, write_id = newWriteId(), { triedBefore = false, onNotStored } = {}) {
  toast(`${what}: sending…`);
  try {
    const { seq } = await write(requestsPath(herd), { write_id, request }, triedBefore);
    toast(`${what}: sent, waiting for the host…`);
    showAnswer(herd, seq, what);
    return true;
  } catch (error) {
    if (!error.mayHaveLanded) onNotStored?.();
    sendFailed(error, what);
    return false;
  }
}

function putDraft(all, key, draft) {
  if (draft) all[key] = draft;
  else delete all[key];
}

function storeDraft(key) {
  const stored = saved(DRAFTS);
  putDraft(stored, key, drafts[key]);
  save(DRAFTS, stored);
}

function setDraft(key, draft) {
  putDraft(drafts, key, draft);
  storeDraft(key);
}

// Another tab may have saved its own draft under `key` since this one did; that one is left in storage.
function reviseDraft(key, revise) {
  const before = JSON.stringify(drafts[key]);
  revise();
  if (JSON.stringify(saved(DRAFTS)[key]) === before) storeDraft(key);
}

function draftKey(herd, member) {
  return `${member.question ? "answer" : "tell"}:${herd}:${member.name}`;
}

function shepherdDraftKey(id) {
  return `shepherd:${id}`;
}

function shepherdDraftKeys(herds) {
  return shepherdsOf(herds).map(({ id }) => shepherdDraftKey(id));
}

// Only a member's answer box has a question; any other box's is null.
function questionsByDraftKey(herds) {
  const members = herds.flatMap((herd) => herd.members.map((member) => [draftKey(herd.name, member), member.question_id]));
  return new Map([...members, ...shepherdDraftKeys(herds).map((key) => [key, null])]);
}

function answersAnotherQuestion(key, draft) {
  return key.startsWith("answer:") && shownQuestions.get(key) !== draft.question_id;
}

// A draft the page stored before `question_id` names its question by text; one sent for the question on show takes its ID, keeping its write ID. Beside a `question_id` the text is stale.
function carryOldDraft(key, draft, questionTexts) {
  if (!("question" in draft)) return;
  reviseDraft(key, () => {
    if (draft.write_id && !draft.question_id && draft.question && draft.question === questionTexts.get(key)) draft.question_id = shownQuestions.get(key);
    delete draft.question;
  });
}

// The herd and member a draft is for; null for a shepherd's. A herd's name may hold a colon, a member's can't.
function draftOwner(key) {
  const [, herd, member] = key.match(/^(?:answer|tell):(.*):([^:]*)$/s) ?? [];
  return member === undefined ? null : { herd, member };
}

// A poll may lack a herd that isn't gone, so a member's draft is left alone until its herd is shown, and a shepherd's stays until it is sent or cleared.
// A send whose reply was lost may have landed, so an answer's write ID is good only for the question it answered: under a later one the authority would take the resend as a duplicate.
function settleDrafts(herds) {
  const questionTexts = new Map(herds.flatMap((herd) => herd.members.map((member) => [draftKey(herd.name, member), member.question])));
  for (const [key, draft] of Object.entries(drafts)) {
    const owner = draftOwner(key);
    const herd = owner && herds.find(({ name }) => name === owner.herd);
    if (owner && !herd) continue;
    carryOldDraft(key, draft, questionTexts);
    if (owner && !herd.members.some(({ name }) => name === owner.member)) reviseDraft(key, () => delete drafts[key]);
    else if (draft.write_id && answersAnotherQuestion(key, draft)) reviseDraft(key, () => delete draft.write_id);
  }
}

function shownText(key) {
  return Array.from(main.querySelectorAll("textarea")).find((text) => text.dataset.key === key);
}

function shownUnsent(key) {
  return Array.from(main.querySelectorAll(".unsent")).find((node) => node.dataset.key === key);
}

function showSending(key) {
  const holder = shownText(key)?.form ?? shownUnsent(key);
  if (holder) holder.querySelector("button").disabled = sending.has(key);
}

// A draft keeps the write ID it was sent under, so sending the same text again after a lost reply applies once.
async function sendDraft(key, submit) {
  const draft = drafts[key];
  if (!draft?.text.trim() || sending.has(key)) return;
  draft.write_id ||= newWriteId();
  draft.question_id = shownQuestions.get(key);
  setDraft(key, draft);
  sending.add(key);
  showSending(key);
  const sent = await submit(draft.text, draft.write_id);
  sending.delete(key);
  showSending(key);
  if (!sent || drafts[key] !== draft) return;
  dropDraft(key);
  const text = shownText(key);
  if (!text) return;
  text.value = "";
  if (text.form.contains(document.activeElement)) document.activeElement.blur();
}

function dropDraft(key) {
  reviseDraft(key, () => delete drafts[key]);
  shownUnsent(key)?.remove();
}

function textForm(key, placeholder, label, submit, ...above) {
  const text = el("textarea", { rows: 2, placeholder, value: drafts[key]?.text || "" });
  text.dataset.key = key;
  text.oninput = () => setDraft(key, text.value ? { text: text.value } : null);
  const button = el("button", { className: "primary", textContent: label, disabled: sending.has(key) });
  const form = el("form", {}, ...above, text, button);
  form.onsubmit = (event) => {
    event.preventDefault();
    sendDraft(key, submit);
  };
  return form;
}

function isOpen(herd, part) {
  return saved(OPEN)[herd]?.[part] ?? OPEN_BY_DEFAULT[part];
}

function saveOpen(herd, part, open) {
  const herds = saved(OPEN);
  herds[herd] = { ...herds[herd], [part]: open };
  save(OPEN, herds);
}

function collapsible(herd, part, summary, ...body) {
  const node = el("details", { className: part, open: isOpen(herd, part) }, summary, ...body);
  // A click runs before the browser flips `open`, so a render right after a tap can't undo it.
  summary.onclick = () => saveOpen(herd, part, !summary.parentElement.open);
  // Find-in-page opens a section with no click. A newly built open <details> fires toggle too, but matches what is saved.
  node.ontoggle = () => {
    if (node.isConnected && node.open !== isOpen(herd, part)) saveOpen(herd, part, node.open);
  };
  return node;
}

function memberView(herd, member) {
  const tell = (what) => (text, write_id) => send(herd, { verb: "tell", member: member.name, text }, `${what} ${member.name}`, write_id);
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
          textForm(draftKey(herd, member), "Your answer", "Answer", tell("answer")),
        ]
      : el("details", { className: "tell" }, el("summary", { className: "muted", textContent: "Tell" }),
          textForm(draftKey(herd, member), `Message for ${member.name}`, "Tell", tell("tell"))),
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

// Two people's shepherds may share a name, and each claims only what is sent to a herd its own person keeps (D409). The reader's own come first.
function shepherdsOf(herds) {
  const shepherds = new Map();
  for (const herd of herds) {
    if (!herd.shepherd) continue;
    const other = herd.keeper && !herd.keeper.mine ? herd.keeper : null;
    const id = other ? `${herd.shepherd}/${other.id}` : herd.shepherd;
    const title = other ? `${other.name}'s ${herd.shepherd}` : herd.shepherd;
    if (!shepherds.has(id)) shepherds.set(id, { id, title, mine: !other, herds: [] });
    shepherds.get(id).herds.push(herd);
  }
  return Array.from(shepherds.values()).sort((a, b) => b.mine - a.mine || order(a.title, b.title));
}

// How a resend of `draft` goes: as it first went to one of `names` that may hold it, since each herd's log knows only its own write IDs.
function triedIn(names, draft) {
  return draft?.tried?.find(({ herd }) => names.includes(herd));
}

function aboutPicker(id, herds, key) {
  const names = herds.map((herd) => herd.name);
  const picker = el("select", { ariaLabel: "About" },
    el("option", { value: "", textContent: "about: no herd in particular" }),
    names.map((name) => el("option", { value: name, textContent: `about: ${name}` })));
  // A message that may have landed is sent again as it was, whatever was picked or missing since.
  const picked = drafts[key]?.tried?.length ? triedIn(names, drafts[key])?.about : saved(ABOUT)[id];
  picker.value = names.includes(picked) ? picked : "";
  picker.onchange = () => {
    save(ABOUT, { ...saved(ABOUT), [id]: picker.value });
    // The write ID a lost reply was sent under names the message as it was then.
    if (drafts[key]) reviseDraft(key, () => (drafts[key] = { text: drafts[key].text }));
  };
  return picker;
}

function ageText(ms) {
  const minutes = Math.max(0, Math.floor(ms / 60000));
  if (minutes < 1) return "just now";
  if (minutes < 60) return `${minutes}m ago`;
  if (minutes < 48 * 60) return `${Math.floor(minutes / 60)}h ago`;
  return `${Math.floor(minutes / (24 * 60))}d ago`;
}

function showAge(node) {
  const age = Date.now() + hostAheadMs - Date.parse(node.dataset.sent);
  const unread = age >= UNREAD_AFTER_MS ? ", no shepherd has picked this up" : "";
  node.textContent = `waiting, sent ${ageText(age)}${unread}`;
}

function messageState(message) {
  if (message.state === "read") return el("span", { className: "badge", textContent: `read on ${message.host}` });
  if (message.state === "replied") return el("span", { className: "badge", textContent: "replied" });
  if (message.state === "withdrawn") return el("span", { className: "badge", textContent: "withdrawn" });
  const age = el("span", { className: "badge blocked waiting" });
  age.dataset.sent = message.at;
  showAge(age);
  return age;
}

function order(a, b) {
  return a < b ? -1 : a > b ? 1 : 0;
}

function later(a, b) {
  return order(a, b) < 0 ? b : a;
}

// A herd's messages and replies as its log has them. Its host's clock may go back, so two times that never do go with each:
// `reached`, the latest up to it, which later entries can't change, for the read mark;
// `placed`, the herd's own times dealt out in log order, for the thread, where one wrong time then moves one place and not all after it.
function entriesOf(herd) {
  const entries = [
    ...herd.shepherd_messages.map((message) => ({ ...message, herd: herd.name })),
    ...herd.shepherd_replies.map((reply) => ({ ...reply, herd: herd.name, answers: herd.shepherd_messages.find(({ seq }) => seq === reply.message), isReply: true })),
  ].sort((a, b) => a.seq - b.seq);
  const times = entries.map((entry) => entry.at).sort(order);
  let reached = "";
  entries.forEach((entry, i) => {
    entry.reached = reached = later(reached, entry.at);
    entry.placed = times[i];
  });
  return entries;
}

// A shepherd's messages and replies across its herds, oldest first.
function threadOf(herds) {
  return herds.flatMap(entriesOf).sort((a, b) => order(a.placed, b.placed) || order(a.herd, b.herd) || a.seq - b.seq).slice(-SHOWN_ENTRIES);
}

// A higher `seq` is newer whatever the clock said; a lower one with a later time is from a herd re-created since.
function isAfterSeen({ herd, reached, seq }) {
  const last = seen[herd];
  return !last?.at || seq > last.seq || order(reached, last.at) > 0;
}

function isUnread(entry) {
  return !!entry.isReply && isAfterSeen(entry);
}

function showUnread() {
  let total = 0;
  for (const badge of main.querySelectorAll(".unread")) {
    const unread = (threads.get(badge.dataset.shepherd) || []).filter(isUnread).length;
    badge.textContent = `${unread} unread`;
    badge.hidden = !unread;
    total += unread;
  }
  document.title = total ? `(${total}) loopherd` : "loopherd";
}

// Another tab may have read further since this one last saved, so the later mark of each herd is kept.
function saveSeen() {
  for (const [herd, mark] of Object.entries(saved(SEEN))) {
    const own = seen[herd];
    // By time first: a mark from before the herd was re-created may have the higher `seq`.
    if (mark?.at && (!own?.at || (order(mark.at, own.at) || mark.seq - own.seq) > 0)) seen[herd] = mark;
  }
  save(SEEN, seen);
}

// A reply counts as read once it has been on the screen; the browser reports none while the page is hidden.
const reading = new IntersectionObserver((changes) => {
  for (const { isIntersecting, target } of changes) {
    const { herd, reached } = target.dataset;
    const seq = Number(target.dataset.seq);
    if (isIntersecting && isAfterSeen({ herd, reached, seq })) seen[herd] = { at: later(reached, seen[herd]?.at ?? ""), seq };
  }
  saveSeen();
  showUnread();
});

function threadPlaces() {
  return new Map(Array.from(main.querySelectorAll(".thread"), (box) => {
    const atEnd = box.scrollHeight - box.scrollTop - box.clientHeight < 8;
    return [box.dataset.shepherd, atEnd ? null : box.scrollTop];
  }));
}

// Back to where it was read, or, for one read to its end, to its first unread reply, else its new end.
function placeThread(box, place) {
  const firstNew = box.querySelector(".new");
  box.scrollTop = place ?? (firstNew ? firstNew.offsetTop : box.scrollHeight);
}

function entryHead(entry, from) {
  return el("div", { className: "muted", textContent: `${String(entry.at ?? "").slice(5, 16).replace("T", " ")} ${from}` });
}

function replyView(reply) {
  const asked = reply.answers?.text ?? "";
  const quoted = asked.length > QUOTED_CHARS ? `${asked.slice(0, QUOTED_CHARS)}…` : asked;
  const node = el("div", { className: isUnread(reply) ? "entry reply new" : "entry reply" },
    entryHead(reply, `${reply.from} on ${reply.host}`),
    quoted ? el("div", { className: "muted quoted", textContent: quoted }) : null,
    el("div", { className: "message", textContent: reply.text }));
  Object.assign(node.dataset, { herd: reply.herd, reached: reply.reached, seq: reply.seq });
  return node;
}

function messageView(message) {
  const withdraw = () => send(message.herd, { verb: "shepherd_withdraw", seq: message.seq }, "withdraw the message");
  const about = message.about ? `, about ${message.about}` : "";
  return el("div", { className: "entry" },
    entryHead(message, `${message.from}${about}`),
    el("div", { className: "message", textContent: message.text }),
    el("div", { className: "row" }, messageState(message),
      message.state === "waiting" ? el("button", { type: "button", textContent: "Withdraw", onclick: withdraw }) : null));
}

function shepherdView({ id, title, herds }) {
  const key = shepherdDraftKey(id);
  const picker = aboutPicker(id, herds, key);
  // The box being typed in outlives updates, so what its section holds is looked up as it is sent.
  const submit = async (text, write_id) => {
    const names = (shepherdsOf(latest).find((s) => s.id === id)?.herds ?? []).map((herd) => herd.name);
    if (!names.length) return toast(`not sent: ${title} has no herd here any more`, true);
    const draft = drafts[key];
    const again = triedIn(names, draft);
    // A pick by hand makes a new message, so a picker that differs from `again` was only rebuilt while its herd was missing.
    const about = again ? again.about : picker.value;
    if (about && !names.includes(about)) return toast(`not sent: ${about} is no longer ${title}'s, so pick what it is about again`, true);
    const request = { verb: "shepherd_tell", text, ...(about && { about }) };
    const to = again?.herd ?? (about || names[0]);
    if (!again) reviseDraft(key, () => (draft.tried = [...(draft.tried ?? []), { herd: to, about }]));
    const onNotStored = () => {
      if (drafts[key] === draft) reviseDraft(key, () => (draft.tried = draft.tried.filter(({ herd }) => herd !== to)));
    };
    return send(to, request, `message ${title}`, write_id, { triedBefore: !!again, onNotStored });
  };
  const form = textForm(key, `Message for ${title}`, "Send", submit, picker);
  form.querySelector("textarea").maxLength = MAX_MESSAGE;
  const unread = el("span", { className: "badge unread", hidden: true });
  unread.dataset.shepherd = id;
  return el("section", { className: "shepherd" },
    el("div", { className: "row" }, el("h2", { textContent: title }), unread),
    threads.get(id).length ? threadView(id, key) : null,
    form);
}

// The drafts of shepherds with no herd here, and so no box: one Send refused would otherwise be out of sight.
function unsentViews(herds) {
  const boxes = new Set(shepherdDraftKeys(herds));
  return Object.entries(drafts)
    .filter(([key, draft]) => key.startsWith(shepherdDraftKey("")) && !boxes.has(key) && draft.text.trim())
    .map(([key, draft]) => unsentView(key, draft.text));
}

// Only the keeper's ID is in the key, and with no herd of theirs here nothing tells their name.
function unsentView(key, text) {
  const [shepherd, other] = key.slice(shepherdDraftKey("").length).split("/");
  const title = other ? `another person's ${shepherd}` : shepherd;
  const node = el("section", { className: "unsent" },
    el("div", { className: "muted", textContent: `Your draft for ${title}, which has no herd here now:` }),
    el("div", { className: "message", textContent: text }),
    el("button", { type: "button", textContent: "Discard", disabled: sending.has(key), onclick: () => dropDraft(key) }));
  node.dataset.key = key;
  return node;
}

function threadView(id, key) {
  const box = el("div", { className: "thread" }, threads.get(id).map((entry) => (entry.isReply ? replyView(entry) : messageView(entry))));
  box.dataset.shepherd = id;
  const summary = el("summary", {}, el("h3", { textContent: "Messages" }));
  const node = collapsible(key, "messages", summary, box);
  // A closed thread has no height to scroll, so it is placed once the tap has opened it.
  summary.addEventListener("click", () => setTimeout(() => placeThread(box, null)));
  return node;
}

// Replaces everything in `live` with `fresh`'s content except `kept`, never detaching it: a detached textarea loses its keyboard and caret.
function replaceAround(kept, twin, live, fresh) {
  if (live === kept) return;
  const liveBranch = Array.from(live.childNodes).find((node) => node.contains(kept));
  const freshBranch = Array.from(fresh.childNodes).find((node) => node.contains(twin));
  for (const node of Array.from(live.childNodes)) if (node !== liveBranch) node.remove();
  const nodes = Array.from(fresh.childNodes);
  const at = nodes.indexOf(freshBranch);
  liveBranch.before(...nodes.slice(0, at));
  liveBranch.after(...nodes.slice(at + 1));
  replaceAround(kept, twin, liveBranch, freshBranch);
}

function render(herds) {
  latest = herds;
  const typing = document.activeElement?.closest("main textarea, main select")?.form.querySelector("textarea");
  const questions = questionsByDraftKey(herds);
  if (typing && !questions.has(typing.dataset.key)) {
    deferred = herds;
    return;
  }
  deferred = null;
  threads = new Map(shepherdsOf(herds).map(({ id, herds: theirs }) => [id, threadOf(theirs)]));
  const places = threadPlaces();
  shownQuestions = questions;
  settleDrafts(herds);
  const fresh = el("main", {}, unsentViews(herds), shepherdsOf(herds).map(shepherdView), herds.length ? herds.map(herdView) : el("p", { textContent: "No herds on this authority." }));
  const texts = Array.from(fresh.querySelectorAll("textarea"));
  const open = new Set(Array.from(main.querySelectorAll("details.tell[open] textarea"), (t) => t.dataset.key));
  for (const text of texts) {
    if (open.has(text.dataset.key)) text.closest("details.tell").open = true;
  }
  reading.disconnect();
  if (typing) {
    const twin = texts.find((text) => text.dataset.key === typing.dataset.key);
    const top = typing.getBoundingClientRect().top;
    replaceAround(typing.form, twin.form, main, fresh);
    // What grew above the box being typed in mustn't move it.
    scrollBy(0, typing.getBoundingClientRect().top - top);
  } else {
    main.replaceChildren(...fresh.childNodes);
  }
  for (const box of main.querySelectorAll(".thread")) placeThread(box, places.get(box.dataset.shepherd) ?? null);
  showUnread();
  for (const reply of main.querySelectorAll(".reply.new")) reading.observe(reply);
}

// The wait lets the tap that took the focus land before its button is rebuilt.
main.addEventListener("focusout", () => setTimeout(() => deferred && render(deferred), RENDER_AFTER_BLUR_MS));

setInterval(() => main.querySelectorAll(".waiting").forEach(showAge), AGE_EVERY_MS);

async function follow() {
  const live = document.getElementById("live");
  let since = null;
  let shown = null;
  while (localStorage.getItem(TOKEN)) {
    try {
      const query = since === null ? "" : "?since=" + encodeURIComponent(since);
      const state = await api("GET", "/v1/phone/state" + query);
      since = state.version;
      hostAheadMs = Date.parse(state.now) - Date.now() || 0;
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

async function checkPairing() {
  if (!localStorage.getItem(TOKEN)) return "unpaired";
  const stalled = new AbortController();
  const timer = setTimeout(() => stalled.abort(), PAIRING_CHECK_MS);
  try {
    await api("GET", "/v1/phone/state", undefined, stalled.signal);
    return "paired";
  } catch (error) {
    return error instanceof Unauthorized ? "unpaired" : "unchecked";
  } finally {
    clearTimeout(timer);
  }
}

async function start() {
  const code = new URLSearchParams(location.hash.slice(1)).get("code");
  if (code) {
    main.replaceChildren(el("p", { className: "muted", textContent: "Checking this phone's pairing…" }));
    const check = await checkPairing();
    if (check !== "paired") return pairing(code, check === "unchecked");
    history.replaceState(null, "", "/phone");
    toast(`This phone is already paired as ${deviceName()}`);
  }
  if (localStorage.getItem(TOKEN)) follow();
  else unpaired();
}

start();
