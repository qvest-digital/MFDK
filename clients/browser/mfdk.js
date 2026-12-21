export function connect({ base = "/api/v1", standby = false } = {}) {
    const url = new URL(base, location.href);
    if (url.origin !== location.origin || url.pathname.startsWith("//") || url.username || url.password || url.search || url.hash) {
        throw Error("expected a same-origin API path");
    }
    const worker = new Worker(new URL("./worker.js", import.meta.url), { type: "module" });
    const calls = new Map();
    const client = new EventTarget();
    let closed = false;

    function issue(name, args, options, slot) {
        return new Promise((resolve, reject) => {
            if (closed) throw Error("client closed");
            const id = crypto.randomUUID();
            const call = JSON.parse(JSON.stringify({ id, name, args, options, slot }));
            worker.postMessage(call);
            calls.set(id, { resolve, reject });
        });
    }

    client.command = (name, args, options) => issue(name, args, options);
    client.set = (name, args, key = "") => issue(name, args, {}, JSON.stringify([name, key]));
    client.close = () => {
        closed = true;
        worker.terminate();
        for (const [id, call] of calls) call.resolve({ status: "unknown", id });
        calls.clear();
    };
    worker.onerror = () => {
        client.close();
        client.dispatchEvent(new CustomEvent("error", { detail: "worker failed" }));
    };
    worker.onmessage = ({ data: { id, result, problem, type, detail } }) => {
        if (closed) return;
        if (id) {
            const call = calls.get(id);
            calls.delete(id);
            if (problem) call.reject(problem);
            else call.resolve(result);
        } else if (type === "login") {
            client.close();
            // Sign-in takes a return path of these characters only.
            const escaped = path => path.replace(/[^\w.~!$&'()*+,;=:@/%?#-]/g, encodeURIComponent);
            let back = escaped(location.pathname + location.search + location.hash);
            // It refuses a longer one, which would lose the path too.
            if (back.length > 2048) back = escaped(location.pathname);
            location.assign("/auth/login?return=" + encodeURIComponent(back));
        } else {
            if (type === "error") client.close();
            client.dispatchEvent(new CustomEvent(type, { detail }));
        }
    };
    worker.postMessage({ base: url.pathname.replace(/\/$/, ""), standby });
    return client;
}
