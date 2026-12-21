import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { Outbox, Stream } from "./protocol.js";

const trace = JSON.parse(readFileSync(new URL("../../crates/mfdk-client/tests/stream.json", import.meta.url)));

test("only a synced view resets backoff, and ack never moves the cursor", () => {
    const s = new Stream();
    for (const [i, messages] of trace.entries()) {
        for (const m of messages) {
            s.receive(m, 0);
            if (m.type === "welcome") assert.equal(s.attempts, i ? 2 : 0);
            s.advance(0, () => {});
        }
        assert.equal(s.cursor, ["b", "c", "fresh"][i]);
        assert.equal(s.view.x, [1, 2, 0][i]);
        assert.equal(s.drops, 0);
        assert.equal(s.attempts, 0);
        assert(s.disconnected(1006) <= 100);
        s.receive(messages[0], 0);
        s.disconnected(1006);
        assert.equal(s.drops, 2);
    }
});

test("deltas switch at the TAI boundary and pending changes upsert", () => {
    const s = new Stream();
    s.receive({ type: "welcome", v: 1, tai: "1700000000:1" }, 10);
    s.receive({ type: "snapshot", cursor: "a", commands: {}, pending: [], view: { "a/b": [] } });
    s.receive({ type: "delta", cursor: "b", applyAt: "1700000000:20000001", ops: [
        { op: "add", path: "/a~1b/-", value: 42 }
    ] }, 11);
    const views = [];
    s.advance(29, v => views.push(v));
    assert.deepEqual(views, []);
    s.advance(30, v => views.push(v));
    assert.deepEqual(views[0].view, { "a/b": [42] });
    s.receive({ type: "pending", change: { id: "p", applyAt: "2:0" } });
    assert.equal(s.pending.get("p").applyAt, "2:0");
    s.receive({ type: "pending", remove: { id: "p" } });
    assert.equal(s.pending.size, 0);
});

test("set retains the newest value per control at the declared rate", () => {
    const sent = [], replies = [];
    const box = new Outbox(r => replies.push(r));
    const flush = t => box.flush(t, text => sent.push(JSON.parse(text).id),
        { gain: { effect: "set", ui: { maxRateHz: 10 } } },
        new Map([["gain", { enabled: true }]]));
    for (const [id, slot] of [["a", "1"], ["b", "1"], ["c", "1"], ["d", "2"]]) {
        box.queue({ id, name: "gain", slot }, 0);
        flush(0);
    }
    assert.equal(replies[0].result.status, "superseded");
    flush(99);
    assert.deepEqual(sent, ["a", "d"]);
    flush(100);
    assert.deepEqual(sent, ["a", "d", "c"]);
    box.lost();
    flush(200);
    assert.equal(sent.length, 3);
    assert.equal(replies.filter(r => r.result.status === "unknown").length, 3);
});

test("a call expires three seconds from issue even while disconnected", () => {
    const replies = [];
    const box = new Outbox(r => replies.push(r));
    box.queue({ id: "key", name: "jam" }, 10);
    assert.equal(box.flush(3009), 3010);
    assert.equal(replies.length, 0);
    box.flush(3010);
    assert.equal(replies[0].result.status, "unknown");
});

test("oversized commands and closed command gates never write", () => {
    const replies = [];
    const box = new Outbox(r => replies.push(r.problem));
    box.queue({ id: "large", name: "jam", args: { text: "a".repeat(66560) } }, 0);
    box.queue({ id: "disabled", name: "jam" }, 0);
    box.flush(0, () => assert.fail("unexpected send"), { jam: {} }, new Map());
    assert.deepEqual(replies.map(p => p.code), ["too_large", "command_unavailable"]);
});
