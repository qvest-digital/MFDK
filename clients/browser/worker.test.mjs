import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";

// Node ids as the API's document types them. Unquoted, one past 2^53 is
// rounded by JSON.parse.
const document = JSON.parse(readFileSync(new URL(
    "../../crates/mfdk-api/tests/golden/timecode-tcgen.asyncapi.json", import.meta.url)));
const nodeId = document.components.messages["replica.status"].payload.properties.replica;
const wire = m => {
    const text = JSON.stringify(m);
    return nodeId.type === "string" ? text : text.replace(/"replica":"(\d+)"/, '"replica":$1');
};

const available = { type: "status", contact: "ok", commands: "available" };
const lost = { ...available, contact: "lost" };

// Exercise the worker's real handlers and timers. Closing a silent
// socket never completes until the test supplies a close event.
async function start(t, standby = true, ids = ["1", "2"]) {
    t.mock.timers.enable({ apis: ["setTimeout", "setInterval", "Date"] });
    const sockets = [], events = [];
    globalThis.performance = { now: Date.now };
    globalThis.location = new URL("https://example.org");
    globalThis.postMessage = m => events.push(structuredClone(m));
    globalThis.onmessage = null;
    globalThis.fetch = async () => ({ ok: true, json: async () => ({ commands: { jam: {} } }) });
    globalThis.WebSocket = class {
        static OPEN = 1;
        readyState = 1;
        sent = [];
        constructor() { sockets.push(this); }
        send(text) { this.sent.push(JSON.parse(text)); }
        close() { this.readyState = 2; }
        end(code = 1001) { this.close(); this.onclose({ code }); }
        receive(m) { this.onmessage({ data: wire(m) }); }
        sync(replica, cursor = "a") {
            this.onopen();
            this.receive({ type: "welcome", v: 1, replica, tai: "0:0" });
            this.receive({ ...available, replica });
            this.receive({ type: "snapshot", cursor, view: { x: cursor }, pending: [],
                commands: { jam: { enabled: true } } });
        }
        delta(cursor, applyAt = "0:0") {
            this.receive({ type: "delta", cursor, applyAt,
                ops: [{ op: "replace", path: "/x", value: cursor }] });
        }
    };
    await import("./worker.js?" + encodeURIComponent(t.name));
    onmessage({ data: { base: "/api/v1", standby } });
    sockets[0].sync(ids[0]);
    if (standby) sockets[1].sync(ids[1]);
    await new Promise(resolve => setImmediate(resolve));
    const issue = () => onmessage({ data: { id: "action", name: "jam", args: {} } });
    const views = () => events.filter(m => m.type === "view").map(m => m.detail.view.x);
    return { sockets, events, issue, views, tick: ms => t.mock.timers.tick(ms) };
}

for (const position of ["behind", "equal", "ahead", "future"]) {
    test("promotion retains the published prefix with spare " + position, async t => {
        const { sockets, views, tick } = await start(t);
        const [primary, spare] = sockets;
        primary.delta("b");
        if (position !== "behind") spare.delta("b");
        if (position === "ahead") spare.delta("c");
        if (position === "future") primary.delta("c", "1:0");
        primary.end();
        assert.deepEqual(views(), ["a", "b"]);
        if (position === "equal") {
            spare.delta("c");
        } else {
            tick(150);
            const replacement = sockets[2];
            replacement.onopen();
            assert.equal(replacement.sent[0].resume, "b");
            replacement.receive({ type: "welcome", v: 1, replica: "3" });
            replacement.receive(available);
            replacement.receive({ type: "resume", from: "b", pending: [], commands: {} });
            replacement.delta("c");
        }
        assert.deepEqual(views(), ["a", "b", "c"]);
    });
}

test("ids that differ in the last digit name two engines", async t => {
    const ids = ["17293822569102704641", "17293822569102704642"];
    const { sockets: [a, b], events } = await start(t, true, ids);
    assert.equal(b.readyState, 1);
    a.end();
    const named = events.filter(m => m.type === "status" && m.detail.replica);
    assert.deepEqual(named.map(m => m.detail.replica), ids);
});

test("a missing close handshake cannot stall recovery or replay a write", async t => {
    const { sockets, events, issue, tick } = await start(t, false);
    issue();
    tick(750);
    assert.equal(events.find(m => m.id === "action")?.result.status, "unknown");
    tick(150);
    sockets[1].sync("2");
    sockets[0].end();
    tick(200);
    assert.equal(sockets.length, 2);
    assert.equal(sockets.flatMap(s => s.sent).filter(m => m.type === "command").length, 1);
    assert.equal(events.filter(m => m.detail?.reason === "disconnected").length, 1);
});

test("a second 4003 without a sync between ends the retries", async t => {
    const { sockets, events, tick } = await start(t, false);
    const settled = () => new Promise(resolve => setImmediate(resolve));
    const errors = () => events.filter(m => m.type === "error").map(m => m.detail);
    for (const synced of [true, true, false]) {
        const last = sockets.length;
        sockets[last - 1].end(4003);
        await settled();
        tick(5000);
        assert.equal(sockets.length, last + 1);
        if (synced) sockets[last].sync("1");
    }
    assert.deepEqual(errors(), []);
    sockets.at(-1).end(4003);
    await settled();
    tick(60000);
    assert.equal(sockets.length, 4);
    assert.deepEqual(errors(), [4003]);
});

test("handshake timeout does not wait for close", async t => {
    const { sockets, tick } = await start(t, false);
    sockets[0].end();
    tick(150);
    tick(6000);
    tick(300);
    assert.equal(sockets.length, 3);
});

for (const side of ["primary", "standby"]) {
    test("brief recovery resets the partition check on " + side, async t => {
        const { sockets: [a, b], tick } = await start(t);
        tick(249);
        a.receive(lost);
        tick(1);
        tick(200);
        if (side === "primary") a.receive(available);
        else b.receive(lost);
        tick(40);
        a.receive(lost);
        b.receive(available);
        b.receive({ type: "pong" });
        a.receive({ type: "pong" });
        tick(10);
        assert.equal(a.readyState, 1);
        tick(250);
        assert.equal(a.readyState, 2);
    });
}

for (const code of [4004, 1009]) {
    test("permanent close " + code + " never retries", async t => {
        const { sockets, events, issue, tick } = await start(t, false);
        issue();
        sockets[0].end(code);
        tick(5000);
        assert.equal(events.find(m => m.type === "error")?.detail, code);
        assert.equal(sockets.length, 1);
        assert.equal(sockets[0].sent.filter(m => m.type === "command").length, 1);
    });
}

test("a closing spare cannot take over even with a recent pong", async t => {
    const { sockets, tick } = await start(t);
    sockets[1].close();
    sockets[0].end();
    tick(150);
    sockets[2].onopen();
    assert.equal(sockets[2].sent[0].resume, "a");
});

test("no promotion while both engines lack contact", async t => {
    const { sockets: [a, b], tick } = await start(t);
    a.receive(lost);
    b.receive(lost);
    tick(500);
    assert.equal(a.readyState, 1);
    assert.equal(b.readyState, 1);
});

test("the search for a standby goes on until another engine answers", async t => {
    const { sockets, tick } = await start(t);
    sockets[1].end();
    const waits = [];
    for (let miss = 0; miss < 40; miss++) {
        let waited = 0;
        while (sockets.length < miss + 3) {
            assert.ok(waited <= 30000, "try " + miss);
            // The primary answers its pings meanwhile.
            sockets[0].receive({ type: "pong" });
            tick(50);
            waited += 50;
        }
        waits.push(waited);
        sockets.at(-1).onopen();
        sockets.at(-1).receive({ type: "welcome", v: 1, replica: "1" });
    }
    assert.ok(waits.slice(10).every(ms => ms >= 15000), "back-off: " + waits);
    for (let waited = 0; waited <= 30000 && sockets.length < 43; waited += 50) {
        sockets[0].receive({ type: "pong" });
        tick(50);
    }
    sockets[42].sync("2");
    sockets[0].end();
    // The standby takes over, and the search for the next one starts.
    assert.equal(sockets[42].readyState, 1);
    assert.equal(sockets.length, 44);
});
