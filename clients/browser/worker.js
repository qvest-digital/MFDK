import { Outbox, Stream } from "./protocol.js";

const emit = (type, detail) => postMessage({ type, detail });
const outbox = new Outbox(reply => postMessage(reply));
const now = () => performance.now();
let primary, spare, base, wantSpare, description, flushTimer, renewTimer, unhealthySince;
let checkedSession = false;
const request = path => fetch(path, {
    redirect: "manual", credentials: "same-origin", cache: "no-store",
    signal: AbortSignal.timeout(5000)
});

async function session() {
    clearTimeout(renewTimer);
    try {
        const response = await request("/auth/session");
        if (response.status === 401 || response.type === "opaqueredirect") {
            emit("login");
            return false;
        }
        if (response.status >= 500) renewTimer = setTimeout(session, 10000);
        if (response.ok) {
            const { renewBy } = await response.json();
            if (renewBy) renewTimer = setTimeout(session, Math.max(10000, renewBy * 1000 - Date.now()));
        }
    } catch {
        // A temporary outage is not evidence of sign-out.
        renewTimer = setTimeout(session, 10000);
    }
    return true;
}

function flush() {
    clearTimeout(flushTimer);
    const s = primary;
    const writable = s.ready && s.socket.readyState === WebSocket.OPEN &&
        s.description && s.status?.commands !== "unavailable" && !s.status?.leaving;
    const due = outbox.flush(now(), writable && (text => s.socket.send(text)),
        s.description?.commands, s.commands);
    if (Number.isFinite(due)) flushTimer = setTimeout(flush, Math.max(0, due - now()));
}

function describe(s) {
    if (!s.description || s !== primary) return;
    if (description && description.descriptor !== s.description.descriptor) {
        emit("schemaChanged", s.description.descriptor);
    }
    const hints = d => JSON.stringify(Object.entries(d.commands).filter(([, c]) => c.ui)
        .map(([name, c]) => [name, c.ui]));
    if (description && hints(description) !== hints(s.description)) emit("uiChanged", s.description);
    description = s.description;
}

function schedule(s) {
    clearTimeout(s.timer);
    s.advance(now(), detail => {
        if (s === primary) emit("view", detail);
    });
    if (s.deadlines.length) s.timer = setTimeout(() => schedule(s), s.deadlines[0].due - now());
}

function publish(s) {
    describe(s);
    emit("status", s.status);
    emit("view", { view: s.view, cursor: s.visible });
    emit("pending", [...s.pending.values()]);
    flush();
}

function promote() {
    outbox.lost();
    const old = primary;
    unhealthySince = null;
    primary = spare;
    spare = null;
    old.retired = true;
    clearTimeout(old.timer);
    old.socket.close();
    publish(primary);
    seek();
}

function seek() {
    if (wantSpare && !spare && primary.ready) {
        spare = new Stream();
        open(spare);
    }
}

function open(s) {
    if (s.retired) return;
    const url = new URL(base + "/ws", location.origin);
    url.protocol = location.protocol === "https:" ? "wss:" : "ws:";
    const ws = s.socket = new WebSocket(url);
    s.description = null;
    const syncTimeout = setTimeout(() => ws.close(), 6000);
    ws.onopen = () => ws.send(JSON.stringify({
        type: "hello", v: 1, resume: s.cursor, topics: ["view", "status", "pending"]
    }));
    ws.onmessage = ({ data }) => {
        if (s.retired || ws.readyState !== WebSocket.OPEN) return;
        const m = JSON.parse(data);
        // Replica ids are u64. Preserve identity beyond Number.MAX_SAFE_INTEGER.
        if (m.type === "welcome") {
            m.replica = JSON.parse(data, (key, value, context) =>
                key === "replica" ? context?.source ?? String(value) : value).replica;
        }
        if (m.type === "ping") return ws.send(JSON.stringify({ type: "pong", t: m.t }));
        if (m.type === "pong") {
            s.pong = now();
            return;
        }
        s.receive(m, now());
        if (m.type === "welcome" && s === primary && s.replica === spare?.replica) {
            spare.socket.close();
        }
        if (m.type === "welcome" && s === spare && s.replica === primary.replica) {
            if (++s.misses >= 16) s.retired = true;
            ws.close();
            return;
        }
        if (m.type === "snapshot" || m.type === "resume") {
            clearTimeout(syncTimeout);
            s.pong = now();
            s.misses = 0;
            if (m.type === "snapshot") {
                s.visible = s.cursor;
                schedule(s);
            }
            if (s === primary) {
                if (m.type === "snapshot") emit("view", { view: s.view, cursor: s.cursor });
                emit("pending", [...s.pending.values()]);
                emit("sync", m.type);
                if (!checkedSession) {
                    checkedSession = true;
                    session();
                }
                seek();
            }
            request(base + "/describe").then(async response => {
                if (!response.ok) throw Error("describe failed");
                const d = await response.json();
                if (s.socket !== ws || s.retired || !s.ready) return;
                s.description = d;
                describe(s);
                flush();
            }).catch(() => ws.close());
        }
        if (m.type === "delta") schedule(s);
        if (s !== primary) return;
        switch (m.type) {
        case "ack": outbox.finish(m.id, m.record); break;
        case "problem":
            if (m.problem.code === "not_applied") outbox.finish(m.id, { status: "unknown", id: m.id });
            else outbox.finish(m.id, null, m.problem);
            break;
        case "status":
        case "commands":
            emit(m.type, m);
            flush();
            break;
        case "command":
            emit("command", m);
            emit("pending", [...s.pending.values()]);
            break;
        case "pending": emit("pending", [...s.pending.values()]); break;
        }
    };
    ws.onclose = async ({ code }) => {
        clearTimeout(syncTimeout);
        if (s.retired) return;
        const delay = s.disconnected(code);
        if (s === primary) {
            outbox.lost();
            emit("status", { commands: "unavailable", reason: "disconnected" });
        }
        if ([4004, 1008, 1009].includes(code)) return emit("error", code);
        if ((code === 4003 || s.drops >= 3) && !await session()) return;
        if (s.retired) return;
        if (s === primary && healthy(spare) && spare.replica !== s.replica) return promote();
        setTimeout(() => open(s), delay);
    };
}

function healthy(s) {
    return s?.ready && s.status?.commands === "available" && s.status.contact === "ok" &&
        !s.status.halted && !s.status.leaving && now() - s.pong < 750;
}

onmessage = ({ data }) => {
    if (!primary) {
        base = data.base;
        wantSpare = data.standby;
        primary = new Stream();
        open(primary);
        setInterval(() => {
            for (const s of [primary, spare]) {
                if (!s?.ready || s.socket.readyState !== WebSocket.OPEN) continue;
                if (now() - s.pong >= 750) s.socket.close();
                else s.socket.send(JSON.stringify({ type: "ping", t: now() }));
            }
            if (primary.ready && !healthy(primary) && healthy(spare) && spare.replica !== primary.replica) {
                unhealthySince ??= now();
                if (now() - unhealthySince >= 250) promote();
            } else unhealthySince = null;
        }, 250);
    } else {
        outbox.queue(data, now());
        flush();
    }
};
