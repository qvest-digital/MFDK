// The page, its worker and the API share an origin. Only the test can
// cut a connection between a submitted command and its reply.
const assert = require("node:assert/strict");
const http = require("node:http");
const net = require("node:net");
const fs = require("node:fs");
const { chromium } = require("playwright");

let port, connection, refuse = false, hold = false, held, sessions = 0, drops = 0;
const server = http.createServer((req, res) => {
    if (req.url === "/" || req.url.startsWith("/auth/login")) {
        res.setHeader("Content-Type", "text/html");
        return res.end("<button>Jam</button>");
    }
    if (["/mfdk.js", "/worker.js", "/protocol.js"].includes(req.url)) {
        res.setHeader("Content-Type", "text/javascript");
        return res.end(fs.readFileSync(__dirname + req.url));
    }
    if (req.url === "/auth/session") sessions++;
    http.get({ host: "127.0.0.1", port, path: req.url, headers: req.headers }, response => {
        res.writeHead(response.statusCode, response.headers);
        response.pipe(res);
    });
});
server.on("upgrade", (req, socket, head) => {
    if (refuse) {
        drops++;
        return socket.destroy();
    }
    const upstream = net.connect(port, "127.0.0.1");
    connection = socket;
    socket.on("close", () => upstream.destroy());
    upstream.on("close", () => socket.destroy());
    upstream.on("error", () => socket.destroy());
    socket.on("error", () => upstream.destroy());
    upstream.write("GET " + req.url + " HTTP/1.1\r\n" +
        Object.entries(req.headers).map(([k, v]) => k + ": " + v).join("\r\n") + "\r\n\r\n");
    upstream.write(head);
    socket.pipe(upstream);
    upstream.on("data", bytes => {
        if (hold) {
            held = held ? Buffer.concat([held, bytes]) : bytes;
            return;
        }
        socket.write(bytes);
    });
});

async function test({ ports, cookie }, origin) {
    port = ports[0];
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
            while (!held?.includes('"ack"')) await new Promise(resolve => setTimeout(resolve, 10));
            assert(await page.isDisabled("button"));
            assert.equal(await page.getAttribute("button", "aria-busy"), "true");
        };
        await waitAck();
        held = null;
        hold = false;
        port = ports[1];
        connection.destroy();
        await page.waitForFunction(() => window.answer?.status === "unknown" && events.includes("resume"));
        await page.waitForFunction(() => events.includes("sha256:02") && events.some(e => e.descriptor === "sha256:02"));
        hold = true;
        await page.click("button");
        await waitAck();
        hold = false;
        connection.write(held);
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
        await page.context().clearCookies();
        connection.destroy();
        await page.waitForURL("**/auth/login?**");
        assert.equal(sessions, 2);
        refuse = true;
        await page.goto(origin);
        await page.evaluate(async () => {
            const { connect } = await import("/mfdk.js");
            connect();
        });
        await page.waitForURL("**/auth/login?**");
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
