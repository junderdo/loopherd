"use strict";

// Runs phone.js as the browser would, against just enough of a DOM for `render` and the pairing check.

const assert = require("node:assert/strict");
const fs = require("node:fs");
const test = require("node:test");
const vm = require("node:vm");

const SCRIPT = fs.readFileSync(process.env.PHONE_JS, "utf8");

function matchesPart(node, part) {
  const [, tag, classes, open] = part.match(/^([a-z0-9]*)((?:\.[a-z]+)*)(\[open\])?$/);
  const has = (node.className || "").split(" ");
  return (!tag || node.tag === tag) && classes.split(".").filter(Boolean).every((name) => has.includes(name)) && (!open || node.open);
}

function matches(node, selector) {
  return selector.split(", ").some((path) => {
    const parts = path.split(" ");
    if (!matchesPart(node, parts.pop())) return false;
    let above = node.parentElement;
    while (parts.length) {
      while (above && !matchesPart(above, parts.at(-1))) above = above.parentElement;
      if (!above) return false;
      parts.pop();
      above = above.parentElement;
    }
    return true;
  });
}

class FakeNode {
  constructor(tag) {
    Object.assign(this, { tag, childNodes: [], parentElement: null, dataset: {}, className: "" });
  }
  adopt(at, nodes) {
    const adopted = nodes.map((node) => (typeof node === "string" ? Object.assign(new FakeNode("#text"), { textContent: node }) : node));
    for (const node of adopted) node.remove();
    this.childNodes.splice(at(), 0, ...adopted);
    for (const node of adopted) node.parentElement = this;
  }
  append(...nodes) {
    this.adopt(() => this.childNodes.length, nodes);
  }
  before(...nodes) {
    this.parentElement.adopt(() => this.parentElement.childNodes.indexOf(this), nodes);
  }
  after(...nodes) {
    this.parentElement.adopt(() => this.parentElement.childNodes.indexOf(this) + 1, nodes);
  }
  remove() {
    if (!this.parentElement) return;
    this.parentElement.childNodes.splice(this.parentElement.childNodes.indexOf(this), 1);
    this.parentElement = null;
  }
  replaceChildren(...nodes) {
    for (const node of [...this.childNodes]) node.remove();
    this.append(...nodes);
  }
  contains(node) {
    return node === this || this.childNodes.some((child) => child.contains(node));
  }
  closest(selector) {
    return matches(this, selector) ? this : (this.parentElement?.closest(selector) ?? null);
  }
  querySelectorAll(selector) {
    return this.childNodes.flatMap((child) => [...(matches(child, selector) ? [child] : []), ...child.querySelectorAll(selector)]);
  }
  querySelector(selector) {
    return this.querySelectorAll(selector)[0] ?? null;
  }
  get form() {
    return this.closest("form");
  }
  addEventListener() {}
  blur() {}
  getBoundingClientRect() {
    return { top: 0 };
  }
}

/** The page as loaded in a browser whose localStorage is `stored`, at a URL ending in `hash`, its requests answered by `fetch`. */
function load(stored = new Map(), { hash = "", fetch } = {}) {
  const main = new FakeNode("main");
  const others = { toast: new FakeNode("div"), live: new FakeNode("div") };
  const document = {
    title: "",
    activeElement: null,
    createElement: (tag) => new FakeNode(tag),
    getElementById: (id) => (id === "main" ? main : others[id]),
  };
  let report;
  let observed = [];
  class IntersectionObserver {
    constructor(callback) {
      report = callback;
    }
    observe(node) {
      observed.push(node);
    }
    disconnect() {
      observed = [];
    }
  }
  const localStorage = {
    getItem: (key) => stored.get(key) ?? null,
    setItem: (key, value) => stored.set(key, String(value)),
    removeItem: (key) => stored.delete(key),
  };
  const timers = new Map();
  let timersSet = 0;
  const page = vm.createContext({
    document, localStorage, IntersectionObserver, URLSearchParams, AbortController, fetch,
    crypto: require("node:crypto").webcrypto,
    location: { hash },
    history: { replaceState() {} },
    scrollBy() {},
    setInterval() {},
    setTimeout: (run, ms = 0) => {
      timers.set(++timersSet, { run, ms });
      return timersSet;
    },
    clearTimeout: (id) => timers.delete(id),
  });
  vm.runInContext(SCRIPT, page);
  return {
    main,
    document,
    render: page.render,
    /** Submits section `at`'s text box holding `text`; resolves to each request it made and the herd it went to. */
    send: async (at, text) => {
      const sent = [];
      page.send = async (herd, request) => sent.push({ herd, ...request });
      const box = main.querySelectorAll(".shepherd")[at].querySelector("textarea");
      box.value = text;
      box.oninput();
      box.form.onsubmit({ preventDefault() {} });
      await new Promise(setImmediate);
      return sent;
    },
    /** Taps Send in section `at`, its box as it is. */
    submit: (at) => main.querySelectorAll(".shepherd")[at].querySelector("form").onsubmit({ preventDefault() {} }),
    /** The texts shown for shepherds with no herd left to send them to. */
    unsent: () => main.querySelectorAll(".unsent").map((node) => node.querySelector(".message").textContent),
    /** Runs each timer set for `ms` or less, and what follows from it. */
    elapse: async (ms) => {
      for (const [id, timer] of [...timers]) if (timer.ms <= ms && timers.delete(id)) timer.run();
      await new Promise(setImmediate);
    },
    said: () => main.querySelectorAll("p").map((node) => node.textContent).join("\n"),
    button: (text) => main.querySelectorAll("button").find((node) => node.textContent === text),
    toast: () => others.toast.textContent,
    headings: () => main.querySelectorAll(".shepherd").map((section) => section.querySelector("h2").textContent),
    threadOf: page.threadOf,
    box: () => main.querySelector(".shepherd").querySelector("textarea"),
    unread: () => main.querySelector(".unread"),
    shown: () => main.querySelectorAll(".message").map((node) => node.textContent),
    showReplies: () => report(observed.map((target) => ({ isIntersecting: true, target }))),
  };
}

const at = (minute, second = 0) => `2026-12-21T10:${String(minute).padStart(2, "0")}:${String(second).padStart(2, "0")}Z`;
const message = (seq, when, text = `m${seq}`) => ({ seq, from: "olive", at: when, about: null, text, state: "waiting" });
const reply = (seq, when, text = `r${seq}`) => ({ seq, message: 1, from: "shepherd", host: "desk", at: when, text });
const olive = { id: "p-olive", name: "olive", mine: true };
const bob = { id: "p-bob", name: "bob", mine: false };
const herd = (name, { messages = [], replies = [], keeper = olive, shepherd = "shepherd" } = {}) => ({
  name, paused: null, queue: { templates: [], max: null }, members: [], mailbox: [],
  shepherd, keeper, shepherd_messages: messages, shepherd_replies: replies,
});

test("a thread merges its herds' messages and replies by time, then herd, then seq", () => {
  const page = load();
  page.render([
    herd("beta", { messages: [message(1, at(3), "third"), message(2, at(5), "beta at five")] }),
    herd("alpha", { messages: [message(4, at(1), "first"), message(9, at(5), "alpha, seq 9")], replies: [reply(7, at(5), "alpha, seq 7"), reply(5, at(2), "second")] }),
  ]);
  assert.deepEqual(page.shown(), ["first", "second", "third", "alpha, seq 7", "alpha, seq 9", "beta at five"]);
});

test("a thread shows its latest 50 entries across herds", () => {
  const messages = Array.from({ length: 30 }, (_, i) => message(i + 1, at(i, 0), `m${i}`));
  const replies = Array.from({ length: 30 }, (_, i) => reply(i + 1, at(i, 30), `r${i}`));
  const page = load();
  page.render([herd("alpha", { messages }), herd("beta", { replies })]);
  assert.equal(page.shown().length, 50);
  assert.deepEqual(page.shown().slice(0, 2), ["m5", "r5"]);
  assert.equal(page.shown().at(-1), "r29");
});

test("replies count as unread until shown, across herds and page loads", () => {
  const stored = new Map();
  const page = load(stored);
  const before = [herd("alpha", { messages: [message(1, at(1))], replies: [reply(2, at(2)), reply(3, at(2))] }), herd("beta", { replies: [reply(2, at(3))] })];
  page.render(before);
  assert.equal(page.unread().textContent, "3 unread");
  assert.equal(page.unread().hidden, false);
  assert.equal(page.document.title, "(3) loopherd");

  page.showReplies();
  assert.equal(page.unread().hidden, true);
  assert.equal(page.document.title, "loopherd");

  const after = [herd("alpha", { replies: [reply(3, at(2)), reply(4, at(2))] }), before[1]];
  const reloaded = load(stored);
  reloaded.render(after);
  assert.equal(reloaded.unread().textContent, "1 unread");
});

test("a herd missing from one poll keeps its replies read", () => {
  const page = load();
  const both = [herd("alpha", { replies: [reply(2, at(2))] }), herd("beta")];
  page.render(both);
  page.showReplies();
  page.render([both[1]]);
  page.render(both);
  assert.equal(page.unread().hidden, true);
});

test("a herd re-created under the same name starts unread, and can be read", () => {
  const page = load();
  page.render([herd("alpha", { replies: [reply(90, at(2))] })]);
  page.showReplies();
  const recreated = [herd("alpha", { replies: [reply(3, at(9))] })];
  page.render(recreated);
  assert.equal(page.unread().textContent, "1 unread");
  page.showReplies();
  page.render(recreated);
  assert.equal(page.unread().hidden, true);
});

test("a newer reply counts as unread, and comes last, though its herd's clock went back", () => {
  const stored = new Map();
  const page = load(stored);
  const before = reply(5, at(5));
  page.render([herd("alpha", { replies: [before] })]);
  page.showReplies();
  const after = [herd("alpha", { replies: [before, reply(6, at(1))] })];
  page.render(after);
  assert.equal(page.unread().textContent, "1 unread");
  assert.deepEqual(page.shown(), ["r5", "r6"]);
  page.showReplies();
  for (const read of [page, load(stored)]) {
    read.render(after);
    assert.equal(read.unread().hidden, true);
  }
});

test("replies from both sides of a clock going back, read together, stay read", () => {
  const page = load();
  const replies = [reply(5, at(5)), reply(6, at(1)), reply(7, at(2))];
  page.render([herd("alpha", { replies })]);
  assert.equal(page.unread().textContent, "3 unread");
  page.showReplies();
  page.render([herd("alpha", { replies })]);
  assert.equal(page.unread().hidden, true);
  page.render([herd("alpha", { replies: replies.slice(1) })]);
  assert.equal(page.unread().hidden, true, "with the reply from before the change no longer kept");
  page.render([herd("alpha", { replies: [...replies.slice(1), reply(8, at(3))] })]);
  assert.equal(page.unread().textContent, "1 unread");
  page.showReplies();
  page.render([herd("alpha", { replies })]);
  assert.equal(page.unread().hidden, true);
});

test("one time stamped ahead in a herd costs another herd's newer entries one place at most", () => {
  const hour = (n) => new Date(Date.UTC(2026, 11, 21, n)).toISOString();
  for (const ahead of [hour(54), "2036-01-01T00:00:00Z"]) {
    const page = load();
    const alpha = herd("alpha", {
      messages: Array.from({ length: 26 }, (_, i) => message(2 * i + 1, i ? hour(2 * i) : ahead, `alpha m${i}`)),
      replies: Array.from({ length: 26 }, (_, i) => reply(2 * i + 2, hour(2 * i + 1), `alpha r${i}`)),
    });
    page.render([alpha, herd("beta")]);
    page.showReplies();
    assert.equal(page.unread().hidden, true);
    const messages = [];
    const replies = [];
    for (let i = 0; i < 50; i++) {
      messages.push(message(2 * i + 1, hour(52 + 2 * i), `beta m${i}`));
      replies.push(reply(2 * i + 2, hour(53 + 2 * i), `beta r${i}`));
      page.render([alpha, herd("beta", { messages, replies })]);
      assert.equal(page.unread().textContent, "1 unread", `exchange ${i}, alpha stamped ${ahead}`);
      const newest = page.shown().slice(-3);
      assert.ok(newest.includes(`beta m${i}`) && newest.includes(`beta r${i}`), `exchange ${i} shown last: ${newest}`);
      page.showReplies();
    }
    const others = page.shown().filter((text) => text.startsWith("alpha"));
    assert.deepEqual(others, ahead > hour(151) ? ["alpha r25"] : [], "alpha keeps only its newest, in the place of its wrong time");
  }
});

test("a herd's newest reply is shown though its older entries, stamped ahead, fill the thread", () => {
  const page = load();
  const replies = Array.from({ length: 50 }, (_, i) => reply(i + 1, at(i, 30)));
  const messages = Array.from({ length: 50 }, (_, i) => message(i + 51, at(i, 40)));
  page.render([herd("alpha", { messages, replies: [...replies.slice(1), reply(101, "2026-12-21T08:00:00Z", "newest")] })]);
  assert.equal(page.shown().at(-1), "newest");
  assert.equal(page.unread().textContent, "1 unread");
});

test("a reply read in one tab stays read after a tab that is behind saves", () => {
  const stored = new Map();
  const [ahead, behind] = [load(stored), load(stored)];
  const earlier = [herd("alpha", { replies: [reply(2, at(2))] }), herd("beta", { replies: [reply(1, at(1))] })];
  const later = [herd("alpha", { replies: [reply(2, at(2)), reply(3, at(3))] }), herd("beta")];
  behind.render(earlier);
  ahead.render(later);
  ahead.showReplies();
  behind.showReplies();
  const reloaded = load(stored);
  reloaded.render([later[0], earlier[1]]);
  assert.equal(reloaded.unread().hidden, true, "alpha as read in one tab, beta as read in the other");
});

test("a tab that read a herd before it was re-created leaves the new herd's replies read", () => {
  const stored = new Map();
  const [old, fresh] = [load(stored), load(stored)];
  old.render([herd("alpha", { replies: [reply(90, at(2))] })]);
  const recreated = [herd("alpha", { replies: [reply(3, at(9))] })];
  fresh.render(recreated);
  fresh.showReplies();
  old.showReplies();
  const reloaded = load(stored);
  reloaded.render(recreated);
  assert.equal(reloaded.unread().hidden, true);
});

test("a draft outlives updates and page loads, and the box being typed in stays in place", () => {
  const stored = new Map();
  const page = load(stored);
  page.render([herd("alpha")]);
  const box = page.box();
  box.value = "feed it";
  box.oninput();

  page.document.activeElement = box;
  page.render([herd("alpha", { replies: [reply(2, at(2))] })]);
  assert.equal(page.box(), box);
  assert.deepEqual(page.shown(), ["r2"]);

  page.document.activeElement = null;
  page.render([herd("alpha", { replies: [reply(2, at(2)), reply(3, at(3))] })]);
  assert.notEqual(page.box(), box);
  assert.equal(page.box().value, "feed it");

  const reloaded = load(stored);
  reloaded.render([herd("alpha")]);
  assert.equal(reloaded.box().value, "feed it");
});

test("a shepherd's draft survives a poll that lacks its herds", () => {
  const stored = new Map();
  const page = load(stored);
  const both = [herd("api", { keeper: bob }), herd("web")];
  page.render(both);
  page.box().value = "feed it";
  page.box().oninput();
  page.render([both[0]]);
  assert.deepEqual(page.headings(), ["bob's shepherd"]);
  page.render(both);
  assert.equal(page.box().value, "feed it");

  const reloaded = load(stored);
  reloaded.render(both);
  assert.equal(reloaded.box().value, "feed it");
});

test("herds naming one shepherd but kept by two people are two sections, the reader's own first", () => {
  const page = load();
  page.render([
    herd("api", { keeper: bob, messages: [message(1, at(1), "to bob's")], replies: [reply(2, at(2), "from bob's")] }),
    herd("web", { messages: [message(1, at(3), "to mine")] }),
  ]);
  assert.deepEqual(page.headings(), ["shepherd", "bob's shepherd"]);
  assert.deepEqual(page.shown(), ["to mine", "to bob's", "from bob's"]);
  assert.equal(page.document.title, "(1) loopherd");
});

test("a message about no herd goes to a herd its section's keeper keeps", async () => {
  const page = load();
  page.render([herd("api", { keeper: bob }), herd("web")]);
  assert.deepEqual(await page.send(0, "pause everything"), [{ herd: "web", verb: "shepherd_tell", text: "pause everything" }]);
  assert.deepEqual(await page.send(1, "pause yours"), [{ herd: "api", verb: "shepherd_tell", text: "pause yours" }]);
});

test("two shepherds of one other person are two sections, each with its own herds", async () => {
  const page = load();
  page.render([herd("api", { keeper: bob }), herd("web", { keeper: bob, shepherd: "shepherd-caelum" })]);
  assert.deepEqual(page.headings(), ["bob's shepherd", "bob's shepherd-caelum"]);
  assert.deepEqual(await page.send(0, "pause api"), [{ herd: "api", verb: "shepherd_tell", text: "pause api" }]);
  assert.deepEqual(await page.send(1, "pause web"), [{ herd: "web", verb: "shepherd_tell", text: "pause web" }]);
});

test("each keeper's section holds its own draft", () => {
  const page = load();
  page.render([herd("api", { keeper: bob }), herd("web")]);
  const boxes = () => page.main.querySelectorAll(".shepherd").map((section) => section.querySelector("textarea"));
  boxes()[1].value = "for bob's";
  boxes()[1].oninput();
  page.render([herd("api", { keeper: bob }), herd("web")]);
  assert.deepEqual(boxes().map((box) => box.value), ["", "for bob's"]);
});

/** Olive's page over her `herds`, she typing in her own shepherd's box with `about` picked, when `after` arrives. */
function typingWhile(herds, about, after) {
  const page = load();
  page.render(herds);
  const box = page.box();
  box.form.querySelector("select").value = about;
  page.document.activeElement = box;
  page.render(after);
  assert.equal(page.box(), box, "the box being typed in stays");
  return page;
}

test("a message about no herd goes to a herd still its section's, though a keeper changed while it was typed", async () => {
  const page = typingWhile([herd("api"), herd("web")], "", [herd("api", { keeper: bob }), herd("web")]);
  assert.deepEqual(page.headings(), ["shepherd", "bob's shepherd"]);
  assert.deepEqual(await page.send(0, "pause everything"), [{ herd: "web", verb: "shepherd_tell", text: "pause everything" }]);
});

test("a message about a herd that left its section while it was typed isn't sent, and stays in its box", async () => {
  const page = typingWhile([herd("api"), herd("web")], "api", [herd("api", { keeper: bob }), herd("web")]);
  assert.deepEqual(await page.send(0, "pause it"), []);
  assert.match(page.toast(), /api is no longer shepherd's/);
  assert.equal(page.box().value, "pause it");
});

test("a message to a shepherd whose last herd left while it was typed isn't sent", async () => {
  const page = typingWhile([herd("api")], "", [herd("api", { keeper: bob })]);
  assert.deepEqual(await page.send(0, "pause everything"), []);
  assert.match(page.toast(), /shepherd has no herd here any more/);
});

test("a message refused because its section has no herd left stays readable until it is discarded", async () => {
  const stored = new Map();
  const before = [herd("api")];
  const after = [herd("api", { keeper: bob })];
  const page = load(stored);
  page.render(before);
  const box = page.box();
  page.document.activeElement = box;
  page.render(after);
  await page.send(0, "pause everything");
  assert.match(page.toast(), /shepherd has no herd here any more/);

  page.document.activeElement = null;
  page.render(after);
  assert.deepEqual(page.headings(), ["bob's shepherd"]);
  assert.deepEqual(page.unsent(), ["pause everything"]);
  page.render([]);
  assert.deepEqual(page.unsent(), ["pause everything"], "with no herds at all");

  const reloaded = load(stored);
  reloaded.render(after);
  assert.deepEqual(reloaded.unsent(), ["pause everything"], "after a reload");

  page.render(before);
  assert.deepEqual(page.unsent(), []);
  assert.equal(page.box().value, "pause everything", "back in its box once its shepherd has a herd");

  reloaded.button("Discard").onclick();
  assert.deepEqual(reloaded.unsent(), []);
  const discarded = load(stored);
  discarded.render(after);
  assert.deepEqual(discarded.unsent(), []);
});

test("a message sent as its section's last herd leaves is no longer shown once it has landed", async () => {
  let land;
  const page = load(new Map(), { fetch: (_path, { method }) => (method === "POST" ? new Promise((done) => (land = done)) : stall()) });
  page.render([herd("api")]);
  page.box().value = "pause everything";
  page.box().oninput();
  page.submit(0);
  page.render([herd("api", { keeper: bob })]);
  assert.deepEqual(page.unsent(), ["pause everything"]);
  land(answered(200, async () => ({ seq: 1 })));
  await page.elapse(0);
  assert.deepEqual(page.unsent(), []);
});

/** A fetch keeping each request posted, which fails unless `answers` has an answer for its herd. */
function posting(answers = {}) {
  const posts = [];
  const fetch = async (path, { method, body }) => {
    if (method !== "POST") return stall();
    const to = path.split("/")[4];
    posts.push({ herd: to, write_id: JSON.parse(body).write_id, about: JSON.parse(body).request.about });
    if (!answers[to]) throw new TypeError("network down");
    return answers[to]();
  };
  return { posts, fetch, answers };
}

/** Taps Send on `page`'s first section, its box as it is, and waits out the retries; the one request it made. */
async function sendsOnce(page, { posts }) {
  posts.length = 0;
  page.submit(0);
  for (const ms of [0, 1000, 2000]) await page.elapse(ms);
  assert.ok(posts.length, "a request was made");
  for (const post of posts) assert.deepEqual(post, posts[0], "one send is one request");
  return posts[0];
}

function type(page, text) {
  page.box().value = text;
  page.box().oninput();
}

const refusedWith = (status, code) => () => answered(status, async () => ({ code, message: code }));

test("a message about no herd whose replies were lost is sent again to the herd first tried while its section has it", async () => {
  const stored = new Map();
  const network = posting();
  const page = load(stored, network);
  page.render([herd("web")]);
  type(page, "pause everything");
  const first = await sendsOnce(page, network);
  assert.equal(first.herd, "web");

  const joined = [herd("api"), herd("web")];
  const reloaded = load(stored, network);
  reloaded.render(joined);
  assert.deepEqual(await sendsOnce(reloaded, network), first, "after a reload");
  page.render(joined);
  assert.deepEqual(await sendsOnce(page, network), first);

  reloaded.render([herd("api")]);
  assert.equal((await sendsOnce(reloaded, network)).herd, "api", "with the herd first tried gone");

  type(page, "pause all of it");
  const changed = await sendsOnce(page, network);
  assert.equal(changed.herd, "api", "a changed text is a new message");
  assert.notEqual(changed.write_id, first.write_id);
});

test("a message whose replies were lost is sent again about what it was, though the remembered pick differs by then", async () => {
  const both = [herd("api"), herd("web")];
  for (const [name, sentWith, pickedSince] of [
    ["the picked herd was missing as it was sent", [both[0]], null],
    ["another tab picked since", both, "web"],
  ]) {
    const stored = new Map(pickedSince ? [] : [["loopherd-about", JSON.stringify({ shepherd: "web" })]]);
    const network = posting();
    const page = load(stored, network);
    page.render(sentWith);
    type(page, "merge it");
    const first = await sendsOnce(page, network);
    assert.deepEqual([first.herd, first.about], ["api", undefined], name);

    if (pickedSince) stored.set("loopherd-about", JSON.stringify({ shepherd: pickedSince }));
    page.render(both);
    const picker = page.box().form.querySelector("select");
    assert.equal(picker.value, "", `${name}: the picker says what the resend is about`);
    assert.deepEqual(await sendsOnce(page, network), first, name);

    picker.value = "web";
    picker.onchange();
    const repicked = await sendsOnce(page, network);
    assert.deepEqual([repicked.herd, repicked.about], ["web", "web"], `${name}: a pick by hand is a new message`);
    assert.notEqual(repicked.write_id, first.write_id);
  }
});

test("a message about a herd whose replies were lost is sent again about it, whether its box was rebuilt or kept since", async () => {
  const both = [herd("api"), herd("web")];
  for (const focused of [false, true]) {
    const stored = new Map();
    const network = posting();
    const page = load(stored, network);
    page.render(both);
    const picker = page.box().form.querySelector("select");
    picker.value = "web";
    picker.onchange();
    type(page, "merge it");
    const first = await sendsOnce(page, network);
    assert.deepEqual([first.herd, first.about], ["web", "web"]);

    stored.delete("loopherd-about");
    page.render([both[0]]);
    if (focused) page.document.activeElement = page.box();
    page.render(both);
    assert.deepEqual(await sendsOnce(page, network), first, `focused: ${focused}`);
    page.document.activeElement = null;
    page.render(both);
    assert.equal(page.box().form.querySelector("select").value, "web");
  }
});

test("a message another herd was tried with meanwhile goes back to the herd first tried once its section has that again", async () => {
  for (const meanwhile of [undefined, refusedWith(409, "host_not_connected")]) {
    const network = posting();
    const page = load(new Map(), network);
    page.render([herd("web")]);
    type(page, "pause everything");
    const first = await sendsOnce(page, network);
    network.answers.api = meanwhile;
    page.render([herd("api")]);
    assert.equal((await sendsOnce(page, network)).herd, "api");
    page.render([herd("api"), herd("web")]);
    assert.deepEqual(await sendsOnce(page, network), first);
  }
});

test("a message its herd refused goes to the section's first herd next, unless a lost reply may have stored it", async () => {
  const away = refusedWith(409, "host_not_connected");
  const limited = refusedWith(429, "rate_limited");
  const broken = refusedWith(500, "internal");
  for (const [name, answers, next] of [
    ["refused as its host is away", [away], "api"],
    ["refused for another reason", [limited], "api"],
    ["refused as its host is away, which the authority says only of a message it lacks, after a lost reply", [null, away], "api"],
    ["refused for another reason after a lost reply", [null, limited], "web"],
    ["answered with a server error", [broken], "web"],
  ]) {
    const network = posting();
    const page = load(new Map(), network);
    page.render([herd("web")]);
    type(page, "pause everything");
    for (const answer of answers) {
      network.answers.web = answer;
      assert.equal((await sendsOnce(page, network)).herd, "web", name);
    }
    page.render([herd("api"), herd("web")]);
    assert.equal((await sendsOnce(page, network)).herd, next, name);
  }
});

test("a refusal after a lost try of the same send may come from a herd that has the message", async () => {
  const network = posting();
  const page = load(new Map(), network);
  page.render([herd("web")]);
  type(page, "pause everything");
  page.submit(0);
  await page.elapse(0);
  network.answers.web = refusedWith(429, "rate_limited");
  await page.elapse(1000);
  assert.match(page.toast(), /rate_limited/);
  page.render([herd("api"), herd("web")]);
  assert.equal((await sendsOnce(page, network)).herd, "web");
});

test("a message can't be discarded while it is being sent", async () => {
  const network = posting();
  const page = load(new Map(), network);
  page.render([herd("api")]);
  type(page, "pause everything");
  page.submit(0);
  page.render([herd("api", { keeper: bob })]);
  assert.equal(page.button("Discard").disabled, true);
  for (const ms of [0, 1000, 2000]) await page.elapse(ms);
  assert.match(page.toast(), /network down/);
  assert.equal(page.button("Discard").disabled, false, "once the send has given up");
  page.button("Discard").onclick();
  assert.deepEqual(page.unsent(), []);
});

const scanned = () => new Map([["loopherd-token", "t"], ["loopherd-device", "olive's phone"]]);
/** A request or body read that ends only by `signal`. */
const stall = (signal) =>
  new Promise((_, fail) => {
    if (signal?.aborted) fail(signal.reason);
    signal?.addEventListener("abort", () => fail(signal.reason));
  });
const answered = (status, json) => ({ ok: status === 200, status, json });

/** A fetch answering each request with the next of `answers`, then stalling. */
function answering(...answers) {
  return async (_path, { signal }) => (answers.length ? answers.shift()(signal) : stall(signal));
}

for (const [stalled, answer] of [
  ["connection", stall],
  ["reply body", (signal) => answered(200, () => stall(signal))],
]) {
  test(`a pairing check whose ${stalled} stalls gives up after 10 s and offers Check again`, async () => {
    const stored = scanned();
    const herds = async () => ({ version: 1, now: at(0), herds: [] });
    const page = load(stored, { hash: "#code=c", fetch: answering(answer, () => answered(200, herds)) });
    await page.elapse(9_999);
    assert.match(page.said(), /Checking this phone's pairing/);

    await page.elapse(10_000);
    assert.match(page.said(), /pairing as olive's phone couldn't be checked/);
    assert.ok(page.button("Pair"), "the pairing form is offered too");
    assert.equal(stored.get("loopherd-token"), "t", "the pairing is kept");

    page.button("Check again").onclick();
    await page.elapse(0);
    assert.match(page.toast(), /already paired as olive's phone/);
  });
}

test("a token refused in a reply whose body stalls is still a refusal", async () => {
  const stored = scanned();
  const page = load(stored, { hash: "#code=c", fetch: answering((signal) => answered(401, () => stall(signal))) });
  await page.elapse(10_000);
  assert.ok(page.button("Pair"));
  assert.equal(page.button("Check again"), undefined);
  assert.equal(stored.has("loopherd-token"), false);
});
