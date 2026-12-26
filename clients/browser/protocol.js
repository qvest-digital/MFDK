// The server emits add, replace and remove, in view order.
function patch(view, { op, path, value }) {
    if (path === "") return value;
    const parts = path.slice(1).split("/").map(s => s.replaceAll("~1", "/").replaceAll("~0", "~"));
    const key = parts.pop();
    let parent = view;
    for (const part of parts) {
        if (!Object.hasOwn(parent, part)) throw Error("missing patch parent");
        parent = parent[part];
    }
    if (Array.isArray(parent) && op !== "replace") {
        const index = key === "-" ? parent.length : Number(key);
        if (op === "remove") parent.splice(index, 1);
        else parent.splice(index, 0, value);
    } else if (op === "remove") {
        delete parent[key];
    } else {
        Object.defineProperty(parent, key, { value, writable: true, enumerable: true, configurable: true });
    }
    return view;
}

function nanos(tai) {
    const [s, ns] = tai.split(":");
    return BigInt(s) * 1000000000n + BigInt(ns);
}

export class Stream {
    attempts = 0;
    misses = 0;
    drops = 0;
    refused = false;
    pending = new Map();
    ready = false;
    deadlines = [];

    disconnected(code) {
        this.ready = false;
        this.status = null;
        if (code === 1006) this.drops++;
        // A search that keeps reaching the primary's engine slows down more.
        const most = this.misses ? 30000 : 2000;
        return Math.min(most, 100 * 2 ** this.attempts++) * (0.5 + Math.random() / 2);
    }

    receive(m, now) {
        switch (m.type) {
        case "welcome":
            if (m.v !== 1) throw Error("unsupported stream version");
            this.replica = m.replica;
            this.clock = now;
            this.tai = m.tai && nanos(m.tai);
            break;
        case "status":
            this.status = m;
            break;
        case "snapshot":
        case "resume":
            if (m.type === "snapshot") {
                this.view = m.view;
                this.cursor = m.cursor;
                this.deadlines = [];
            } else if (!this.cursor || m.from !== this.cursor) {
                throw Error("unexpected resume");
            }
            this.pending = new Map(m.pending.map(p => [p.id, p]));
            this.commands = new Map(Object.entries(m.commands));
            this.ready = true;
            this.attempts = this.drops = 0;
            this.refused = false;
            break;
        case "commands":
            this.commands.set(m.name, { enabled: m.enabled });
            break;
        case "pending": {
            const item = m.add ?? m.change;
            if (item) this.pending.set(item.id, { ...this.pending.get(item.id), ...item });
            else this.pending.delete(m.remove.id);
            break;
        }
        case "command":
            this.pending.delete(m.id);
            break;
        case "delta": {
            if (!this.ready) throw Error("delta before sync");
            const due = this.tai == null ? now : this.clock + Number(nanos(m.applyAt) - this.tai) / 1e6;
            this.deadlines.push({ due, message: m });
            this.cursor = m.cursor;
            break;
        }
        }
    }

    advance(now, emit) {
        while (this.deadlines[0]?.due <= now) {
            const { message } = this.deadlines.shift();
            this.view = message.ops.reduce(patch, this.view);
            this.visible = message.cursor;
            emit({ view: this.view, applyAt: message.applyAt, cursor: message.cursor });
        }
    }
}

// One slot per continuous control. Taking a write consumes it before
// send, even if the socket fails before the acknowledgement.
export class Outbox {
    calls = new Map();
    slots = new Map();
    after = new Map();

    constructor(settle) {
        this.settle = settle;
    }

    finish(id, result, problem) {
        const call = this.calls.get(id);
        if (!call) return;
        this.calls.delete(id);
        if (this.slots.get(call.slot) === id) this.slots.delete(call.slot);
        this.settle({ id, result, problem });
    }

    queue({ id, name, args, slot, options }, now) {
        if (slot) this.finish(this.slots.get(slot), { status: "superseded" });
        if (this.calls.size >= 64) return this.settle({ id, problem: { code: "too_many_in_flight" } });
        const text = JSON.stringify({ ...options, type: "command", id, name, args });
        if (new TextEncoder().encode(text).length > 65 * 1024) {
            return this.settle({ id, problem: { status: 413, code: "too_large" } });
        }
        if (slot) this.slots.set(slot, id);
        this.calls.set(id, { slot, name, text, until: now + 3000 });
    }

    lost() {
        for (const [id, call] of this.calls) {
            if (!call.text) this.finish(id, { status: "unknown", id });
        }
    }

    flush(now, send, declarations, commands) {
        let next = Infinity;
        for (const [id, call] of this.calls) {
            if (now >= call.until) {
                this.finish(id, { status: "unknown", id });
                continue;
            }
            next = Math.min(next, call.until);
            if (!send || !call.text) continue;
            const declaration = declarations[call.name];
            if (!commands.get(call.name)?.enabled || !declaration ||
                (call.slot && declaration.effect !== "set")) {
                this.finish(id, null, { code: "command_unavailable" });
                continue;
            }
            if (call.slot) {
                const due = this.after.get(call.slot) ?? 0;
                if (now < due) {
                    next = Math.min(next, due);
                    continue;
                }
                this.after.set(call.slot, now + 1000 / (declaration.ui?.maxRateHz || 50));
                this.slots.delete(call.slot);
            }
            const text = call.text;
            call.text = null;
            send(text);
        }
        return next;
    }
}
