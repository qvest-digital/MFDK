// The page, its worker and the API share an origin. Only the test can
// cut a connection between a submitted command and its reply.
const assert = require("node:assert/strict");
const http = require("node:http");
const net = require("node:net");
const fs = require("node:fs");
const { chromium } = require("playwright");

let csp, httpPort, wsPort, connection, refuse = false, hold = false, held;
let sessions = 0, drops = 0, upgrades = 0, descriptions = 0, pongs = 0;
const closes = [];
const server = http.createServer((req, res) => {
    // The policy a function's own UI is served under by default.
    res.setHeader("Content-Security-Policy", csp);
    if (req.url === "/" || req.url.startsWith("/auth/login")) {
        res.setHeader("Content-Type", "text/html");
        return res.end("<button>Jam</button>");
    }
    if (["/mfdk.js", "/worker.js", "/protocol.js"].includes(req.url)) {
        res.setHeader("Content-Type", "text/javascript");
        return res.end(fs.readFileSync(__dirname + req.url));
    }
    if (req.url === "/auth/session") sessions++;
    if (req.url === "/api/v1/describe") descriptions++;
    http.get({ host: "127.0.0.1", port: httpPort, path: req.url, headers: req.headers }, response => {
        res.writeHead(response.statusCode, response.headers);
        response.pipe(res);
    });
});
server.on("upgrade", (req, socket, head) => {
    upgrades++;
    if (refuse) {
        drops++;
        return socket.destroy();
    }
    const upstream = net.connect(wsPort, "127.0.0.1");
    connection = socket;
    socket.on("close", () => upstream.destroy());
    upstream.on("close", () => socket.destroy());
    upstream.on("error", () => socket.destroy());
    socket.on("error", () => upstream.destroy());
    upstream.write("GET " + req.url + " HTTP/1.1\r\n" +
        Object.entries(req.headers).map(([k, v]) => k + ": " + v).join("\r\n") + "\r\n\r\n");
    upstream.write(head);
    socket.pipe(upstream);
    // The test server sends unmasked, unfragmented frames. Separate
    // them even when a TCP read contains a partial frame or several.
    let buffer = Buffer.alloc(0), upgraded = false;
    upstream.on("data", bytes => {
        buffer = Buffer.concat([buffer, bytes]);
        if (!upgraded) {
            const end = buffer.indexOf("\r\n\r\n");
            if (end < 0) return;
            socket.write(buffer.subarray(0, end + 4));
            buffer = buffer.subarray(end + 4);
            upgraded = true;
        }
        while (buffer.length >= 2) {
            const opcode = buffer[0] & 15;
            const size = buffer[1];
            assert(size < 127);
            const header = size === 126 ? 4 : 2;
            if (buffer.length < header) return;
            const end = header + (size === 126 ? buffer.readUInt16BE(2) : size);
            if (buffer.length < end) return;
            const frame = buffer.subarray(0, end);
            buffer = buffer.subarray(end);
            if (opcode === 8 && frame.length >= header + 2) closes.push(frame.readUInt16BE(header));
            if (opcode === 1) {
                const { type } = JSON.parse(frame.subarray(header));
                if (type === "pong") pongs++;
                if (hold && type === "ack") {
                    held = { socket, frame };
                    continue;
                }
            }
            socket.write(frame);
        }
    });
});

async function test({ ports, cookie, csp: policy }, origin) {
    csp = policy;
    httpPort = wsPort = ports[0];
    const browser = await chromium.launch();
    try {
        const page = await browser.newPage();
        page.setDefaultTimeout(7000);
        page.on("pageerror", e => console.error(e));
        await page.goto(origin);
        await page.context().addCookies([{
            url: origin.replace("http:", "https:") + "/", name: cookie.split("=")[0], value: cookie.slice(cookie.indexOf("=") + 1),
            httpOnly: true, secure: true, sameSite: "Lax"
        }]);
        await page.evaluate(async () => {
            const { connect } = await import("/mfdk.js");
            window.events = [];
            window.client = connect();
            for (const type of ["sync", "schemaChanged", "uiChanged", "error"]) {
                client.addEventListener(type, e => events.push(e.detail ?? type));
            }
            const button = document.querySelector("button");
            button.onclick = async () => {
                button.disabled = true;
                button.setAttribute("aria-busy", "true");
                try {
                    window.answer = await client.command("jam", { tc_frames: 1 });
                } finally {
                    button.disabled = false;
                    button.removeAttribute("aria-busy");
                }
            };
        });
        await page.waitForFunction(() => events.includes("snapshot"));
        hold = true;
        await page.click("button");
        const waitAck = async () => {
            const deadline = Date.now() + 2000;
            const before = pongs;
            while (!held || before === pongs) {
                assert(Date.now() < deadline, "missing ack or heartbeat");
                await new Promise(resolve => setTimeout(resolve, 10));
            }
            assert.equal(held.socket, connection);
            assert(await page.isDisabled("button"));
            assert.equal(await page.getAttribute("button", "aria-busy"), "true");
        };
        await waitAck();
        held = null;
        hold = false;
        wsPort = ports[1];
        connection.destroy();
        await page.waitForFunction(() => window.answer?.status === "unknown" && events.includes("resume"));
        // A new stream may initially read the old descriptor.
        const limit = Date.now() + 3000;
        while (descriptions < 2) {
            assert(Date.now() < limit, "missing second descriptor read");
            await new Promise(resolve => setTimeout(resolve, 10));
        }
        assert.equal(await page.evaluate(() => events.includes("sha256:02")), false);
        httpPort = ports[1];
        await page.waitForFunction(() => events.includes("sha256:02") && events.some(e => e.descriptor === "sha256:02"));
        hold = true;
        await page.click("button");
        await waitAck();
        hold = false;
        held.socket.write(held.frame);
        await page.waitForFunction(() => answer.status === "applied");
        assert(await page.isEnabled("button"));
        const refused = await page.evaluate(async () => {
            try {
                await client.set("jam", { tc_frames: -1 });
            } catch (problem) {
                return problem.code;
            }
        });
        assert.equal(refused, "schema");
        const before = upgrades;
        await page.context().clearCookies();
        connection.destroy();
        await page.waitForURL("**/auth/login?**");
        assert.equal(upgrades - before, 1);
        assert.deepEqual(closes, [4003]);
        assert.equal(sessions, 2);
        refuse = true;
        await page.goto(origin);
        await page.evaluate(async () => {
            const { connect } = await import("/mfdk.js");
            connect();
        });
        await page.waitForURL("**/auth/login?**");
        assert.equal(upgrades - before, 4);
        assert.equal(drops, 3);
        assert.equal(sessions, 3);
    } finally {
        await browser.close();
    }
}

setTimeout(() => { console.error("browser test timed out"); process.exit(1); }, 60000);
server.listen(0, "127.0.0.1", () => {
    const origin = "http://127.0.0.1:" + server.address().port;
    console.log(origin);
    let bytes = "";
    process.stdin.on("data", chunk => { bytes += chunk; });
    process.stdin.on("end", () => {
        test(JSON.parse(bytes), origin).then(() => process.exit(0), e => {
            console.error(e);
            process.exit(1);
        });
    });
});
