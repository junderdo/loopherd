"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const test = require("node:test");
const vm = require("node:vm");

const script = fs.readFileSync(process.env.PHONE_JS, "utf8");

function node() {
  return {
    dataset: {},
    childNodes: [],
    append() {},
    addEventListener() {},
    replaceChildren() {},
    querySelector: () => node(),
    querySelectorAll: () => [],
  };
}

function browser() {
  const kept = new Map([["loopherd-device", "phone"]]);
  return {
    getItem: (name) => kept.get(name) ?? null,
    setItem: (name, value) => kept.set(name, String(value)),
    removeItem: (name) => kept.delete(name),
    drafts: () => JSON.parse(kept.get("loopherd-drafts") ?? "{}"),
  };
}

function tab(localStorage) {
  const sent = [];
  let online = true;
  const fetch = async (path, { method, body }) => {
    if (method === "POST") sent.push(JSON.parse(body).write_id);
    if (!online) throw new TypeError("network down");
    return { ok: true, status: 200, json: async () => ({ seq: 1, done: { code: 0 } }) };
  };
  const page = vm.createContext({
    localStorage,
    fetch,
    crypto: globalThis.crypto,
    location: { hash: "" },
    document: { getElementById: node, createElement: node, activeElement: null },
    IntersectionObserver: class {
      observe() {}
      disconnect() {}
    },
    URLSearchParams,
    setInterval() {},
    setTimeout: (run) => setImmediate(run),
    clearTimeout() {},
  });
  vm.runInContext(script, page);
  const herd = (name, members) => ({ name, paused: null, queue: { templates: [], max: null }, members, mailbox: [] });
  return {
    type: (key, text) => page.setDraft(key, { text }),
    show: (...members) => page.render([herd("alpha", members)]),
    /** Renders a poll that lacks alpha, the herd every draft here is for. */
    miss: () => page.render([herd("beta", [])]),
    async send(key, { replyLost = false } = {}) {
      online = !replyLost;
      const from = sent.length;
      await page.sendDraft(key, (text, write_id) => page.send("alpha", { verb: "tell", member: "lh-1", text }, "tell", write_id));
      const ids = new Set(sent.slice(from));
      assert.equal(ids.size, 1, "one send goes out under one write ID");
      return [...ids][0];
    },
  };
}

const TELL = "tell:alpha:lh-1";
const ANSWER = "answer:alpha:lh-1";
const quiet = { name: "lh-1", question: null, question_id: null };
const asking = (question_id, question = "merge?") => ({ name: "lh-1", question, question_id });

test("a tell resent after a question opened and closed reuses its write ID", async () => {
  const page = tab(browser());
  page.show(quiet);
  page.type(TELL, "rebase first");
  const first = await page.send(TELL, { replyLost: true });
  page.show(asking("q1"));
  page.show(quiet);
  assert.equal(await page.send(TELL), first);
});

test("a tell sent after a reload during a question reuses its write ID", async () => {
  const storage = browser();
  const page = tab(storage);
  page.show(quiet);
  page.type(TELL, "rebase first");
  const first = await page.send(TELL, { replyLost: true });
  const reloaded = tab(storage);
  reloaded.show(asking("q1"));
  reloaded.show(quiet);
  assert.equal(await reloaded.send(TELL), first);
});

test("a render keeps the drafts and write IDs another tab saved", async () => {
  const storage = browser();
  const [one, two] = [tab(storage), tab(storage)];
  one.show(quiet);
  two.show(quiet);
  two.type(TELL, "rebase first");
  const sent = await two.send(TELL, { replyLost: true });
  one.show(asking("q1"));
  assert.equal(storage.drafts()[TELL]?.text, "rebase first");
  assert.equal(storage.drafts()[TELL].write_id, sent);
});

test("typing in one tab keeps the other tab's drafts", () => {
  const storage = browser();
  const [one, two] = [tab(storage), tab(storage)];
  two.type(TELL, "from two");
  one.type(ANSWER, "from one");
  assert.deepEqual(Object.keys(storage.drafts()).sort(), [ANSWER, TELL]);
});

test("a render that settles a stale draft leaves a newer one another tab saved under the same key", async () => {
  const storage = browser();
  const one = tab(storage);
  one.show(asking("q1"));
  one.type(ANSWER, "yes");
  await one.send(ANSWER, { replyLost: true });
  const two = tab(storage);
  two.show(asking("q2"));
  two.type(ANSWER, "no");
  const newer = await two.send(ANSWER, { replyLost: true });
  one.show(asking("q2"));
  assert.equal(storage.drafts()[ANSWER].text, "no");
  assert.equal(storage.drafts()[ANSWER].write_id, newer);
});

test("a send taken in one tab leaves what another tab typed since", async () => {
  const storage = browser();
  const [one, two] = [tab(storage), tab(storage)];
  one.show(quiet);
  one.type(TELL, "from one");
  const sending = one.send(TELL);
  two.type(TELL, "from two");
  await sending;
  assert.equal(storage.drafts()[TELL]?.text, "from two");
});

test("a render drops a gone member's drafts from storage", () => {
  const storage = browser();
  const page = tab(storage);
  page.show(quiet);
  page.type(TELL, "rebase first");
  page.show();
  assert.deepEqual(storage.drafts(), {});
});

test("a member's drafts survive a poll that lacks its herd", () => {
  const storage = browser();
  const page = tab(storage);
  page.show(quiet);
  page.type(TELL, "rebase first");
  page.type(ANSWER, "yes");
  page.miss();
  page.show(quiet);
  assert.deepEqual(storage.drafts(), { [TELL]: { text: "rebase first" }, [ANSWER]: { text: "yes" } });
});

test("an answer resent after a poll that lacked its herd reuses its write ID", async () => {
  const page = tab(browser());
  page.show(asking("q1"));
  page.type(ANSWER, "yes");
  const first = await page.send(ANSWER, { replyLost: true });
  page.miss();
  page.show(asking("q1"));
  assert.equal(await page.send(ANSWER), first);
});

test("an answer resent to the question it was sent for reuses its write ID", async () => {
  const page = tab(browser());
  page.show(asking("q1"));
  page.type(ANSWER, "yes");
  const first = await page.send(ANSWER, { replyLost: true });
  page.show(asking("q1"));
  assert.equal(await page.send(ANSWER), first);
});

test("the same question asked again gets a fresh write ID", async () => {
  const page = tab(browser());
  page.show(asking("q1"));
  page.type(ANSWER, "yes");
  const first = await page.send(ANSWER, { replyLost: true });
  page.show(asking("q2"));
  assert.notEqual(await page.send(ANSWER), first);
});

// What the page before `question_id` left in storage for an answer whose reply was lost.
function upgraded(question) {
  const storage = browser();
  storage.setItem("loopherd-drafts", JSON.stringify({ [ANSWER]: { text: "yes", write_id: "phone-old-1", question } }));
  return { storage, page: tab(storage) };
}

test("an old page's answer draft keeps its write ID for the question it was sent for", async () => {
  const { storage, page } = upgraded("merge?");
  page.show(asking("q1"));
  assert.deepEqual(storage.drafts()[ANSWER], { text: "yes", write_id: "phone-old-1", question_id: "q1" });
  assert.equal(await page.send(ANSWER, { replyLost: true }), "phone-old-1");
  page.show(asking("q2"));
  assert.notEqual(await page.send(ANSWER), "phone-old-1");
});

test("an old page's answer draft keeps its write ID though the first poll lacks its herd", async () => {
  const { page } = upgraded("merge?");
  page.miss();
  page.show(asking("q1"));
  assert.equal(await page.send(ANSWER), "phone-old-1");
});

test("an old page's answer draft loses its write ID under another question", async () => {
  const { storage, page } = upgraded("rebase?");
  page.show(asking("q1"));
  assert.deepEqual(storage.drafts()[ANSWER], { text: "yes" });
  assert.notEqual(await page.send(ANSWER), "phone-old-1");
});

// The page that first had `question_id` left the old `question` beside it when it sent an old draft again.
for (const question of ["rebase?", "merge?"]) {
  test(`a draft sent for "${question}" under its question ID isn't carried to a later question its old text matches`, async () => {
    const storage = browser();
    storage.setItem("loopherd-drafts", JSON.stringify({ [ANSWER]: { text: "yes", question: "merge?", write_id: "phone-old-2", question_id: "q1" } }));
    const sentFor = tab(storage);
    sentFor.show(asking("q1", question));
    assert.deepEqual(storage.drafts()[ANSWER], { text: "yes", write_id: "phone-old-2", question_id: "q1" });
    storage.setItem("loopherd-drafts", JSON.stringify({ [ANSWER]: { text: "yes", question: "merge?", write_id: "phone-old-2", question_id: "q1" } }));
    const later = tab(storage);
    later.show(asking("q2", "merge?"));
    assert.equal(storage.drafts()[ANSWER].write_id, undefined);
    assert.notEqual(await later.send(ANSWER), "phone-old-2");
  });
}

test("an old page's tell draft keeps its write ID and drops its question", async () => {
  const storage = browser();
  storage.setItem("loopherd-drafts", JSON.stringify({ [TELL]: { text: "rebase first", write_id: "phone-old-1", question: null } }));
  const page = tab(storage);
  page.show(quiet);
  assert.deepEqual(storage.drafts()[TELL], { text: "rebase first", write_id: "phone-old-1" });
  assert.equal(await page.send(TELL), "phone-old-1");
});
