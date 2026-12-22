import test from "node:test";
import assert from "node:assert/strict";
import { connect } from "./mfdk.js";

function signIn(address) {
    let worker, target;
    globalThis.Worker = class {
        constructor() { worker = this; }
        postMessage() {}
        terminate() {}
    };
    globalThis.location = Object.assign(new URL(address, "https://example.org"), {
        assign: url => { target = new URL(url, "https://example.org"); }
    });
    connect();
    worker.onmessage({ data: { type: "login" } });
    assert.equal(target.pathname, "/auth/login");
    return target.searchParams.get("return");
}

// Sign-in brings the browser back to the page it left, query and
// fragment included, in the characters the API takes in a return path.
test("sign-in returns to the whole address of the page", () => {
    assert.equal(signIn("/panel?view=2&in[]=a|b#top"), "/panel?view=2&in%5B%5D=a%7Cb#top");
});

// The API takes at most 2048 bytes.
test("sign-in returns to the path of a page with a longer address", () => {
    const longest = "/panel?" + "v".repeat(2041);
    assert.equal(signIn(longest), longest);
    assert.equal(signIn(longest + "v"), "/panel");
});
