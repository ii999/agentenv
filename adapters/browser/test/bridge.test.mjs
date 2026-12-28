// Real, disposable browser and HTTP fixtures. The page returns event counts
// and match booleans only. No live accounts or user browser profiles are used.
import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { access, mkdtemp, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { setTimeout as delay } from "node:timers/promises";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { chromium, firefox, webkit } from "playwright-core";

const cli = process.env.AGENTENV_LAB_CLI ?? fileURLToPath(new URL("../../../target/debug/agentenv" + (process.platform === "win32" ? ".exe" : ""), import.meta.url));
const core = fileURLToPath(new URL("../node_modules/playwright-core", import.meta.url));
const family = process.env.AGENTENV_LAB_BROWSER ?? "chromium";
const browserType = {chromium, firefox, webkit}[family];
const marker = "synthetic-bridge-marker";
const html = `<form><input id="user"><input type="password" id="pass"><button>Submit</button></form>
<script>
  window.results = {user:0, pass:0, submitted:0};
  document.querySelector("form").onsubmit = (event) => { event.preventDefault(); results.submitted++; };
  document.querySelector("#user").oninput = event => { if (event.target.value === "lab-user") results.user++; };
  document.querySelector("#pass").oninput = event => { if (event.target.value === "${marker}") results.pass++; };
</script>`;

async function listen(server) {
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return server.address().port;
}

async function invoke(dir, args, extra = {}, during) {
  const child = spawn(cli, ["credential", "fill", "--json", ...args], {
    cwd: dir, timeout: 15000, stdio: ["ignore", "pipe", "pipe"],
    env: {
      PATH: process.env.PATH, SystemRoot: process.env.SystemRoot,
      HOME: dir, AGENTENV_FILE: join(dir, "config.toml"), AGENTENV_NO_PROJECT: "1",
      AGENTENV_PLAYWRIGHT_CORE: core, LAB_VALUE: marker, ...extra,
    },
  });
  let stdout = "", stderr = "";
  child.stdout.on("data", chunk => stdout += chunk);
  child.stderr.on("data", chunk => stderr += chunk);
  const exited = once(child, "close");
  if (during) await during(child);
  const [code] = await exited;
  assert.ok(!(stdout + stderr).includes(marker), "the CLI must not echo the fixture value");
  return {code, stdout, stderr};
}

test(family + " shares the host session and enforces fill constraints", async t => {
  const dir = await mkdtemp(join(tmpdir(), "agentenv-playwright-"));
  t.after(() => rm(dir, { recursive: true, force: true }));
  const other = createServer((_req, res) => res.end(html));
  const secondOrigin = "http://127.0.0.1:" + await listen(other);
  t.after(() => other.close());
  const server = createServer((req, res) => {
    if (req.url === "/username-lookup") {
      setTimeout(() => res.end("done"), 2500);
      return;
    }
    res.setHeader("Content-Type", "text/html");
    res.end(req.url === "/frame" ? '<iframe src="' + secondOrigin + '/login"></iframe>' : html);
  });
  const origin = "http://127.0.0.1:" + await listen(server);
  t.after(() => server.close());
  const url = origin + "/login";
  const provider = join(dir, "issue.cjs");
  await writeFile(provider, `
    const fs = require("node:fs");
    fs.writeFileSync("ready", "");
    const wait = setInterval(() => {
      if (fs.existsSync("release")) {
        clearInterval(wait);
        process.stdout.write(process.env.LAB_VALUE);
      }
    }, 20);
  `);
  const config = `version = 1
default_profile = "work"
[profiles.work]
description = "Browser fixtures."
[profiles.work.portal]
description = "Test login."
kind = "login"
url = "${url}"
username = "lab-user"
password = "credential://portal"
[profiles.work.portal.fields]
username = "#user"
password = "#pass"
[credentials.portal]
description = "Fixture input."
provider = "env"
usages = ["fill"]
name = "LAB_VALUE"
fill = { origins = ["${origin}"] }
[credentials.wait]
description = "Wait for a test marker."
provider = "command"
usages = ["fill"]
argv = ${JSON.stringify([process.execPath, provider])}
fill = { origins = ["${origin}"] }
`;
  await writeFile(join(dir, "config.toml"), config, { mode: 0o600 });

  const probe = createServer();
  const port = await listen(probe);
  await new Promise(resolve => probe.close(resolve));
  const browser = await browserType.launch({
    executablePath: process.env.AGENTENV_LAB_EXECUTABLE,
    headless: true,
    args: family === "chromium" ? ["--remote-debugging-port=" + port] : [],
  });
  t.after(() => browser.close());
  const context = await browser.newContext();
  const page = await context.newPage();
  const { endpoint } = await browser.bind("agentenv-test", {host:"127.0.0.1", port:0});
  const backends = [["--backend", "playwright", "--browser", family, "--endpoint", endpoint]];
  if (family === "chromium") backends.push(["--backend","cdp","--endpoint","http://127.0.0.1:" + port]);

  for (const backend of backends) {
    await t.test(backend[1] + " fills both fields and keeps the page open", async () => {
      await page.goto(url);
      const result = await invoke(dir, ["--with", "portal", ...backend]);
      assert.equal(result.code, 0, result.stderr);
      assert.equal(JSON.parse(result.stdout).effect, "fields-filled");
      assert.equal(browser.contexts().length, 1);
      assert.equal(context.pages().length, 1);
      assert.deepEqual(await page.evaluate(() => window.results), {user:1, pass:1, submitted:0});
      await page.goto(url + "?next=1");
      const single = await invoke(dir, ["portal", ...backend, "--page-url", url, "--page-match", "origin-path", "--selector", "#pass"]);
      assert.equal(single.code, 0, single.stderr);
      assert.equal(JSON.parse(single.stdout).effect, "field-filled");
      assert.deepEqual(await page.evaluate(() => window.results), {user:0, pass:1, submitted:0});
    });
    await t.test(backend[1] + " rejects ambiguity and a different frame origin before lookup", async () => {
      const duplicate = await context.newPage();
      await duplicate.goto(url);
      await page.goto(url);
      const result = await invoke(dir, ["--with","portal", ...backend], {LAB_VALUE: ""});
      assert.equal(result.code, 8, result.stderr);
      assert.match(result.stderr, /page-ambiguous/);
      await duplicate.close();
      await page.goto(origin + "/frame");
      const frame = await invoke(dir, ["portal", ...backend, "--page-url", origin + "/frame", "--frame-selector","iframe","--selector","#pass"], {LAB_VALUE: ""});
      assert.equal(frame.code, 8, frame.stderr);
      assert.match(frame.stderr, /permission/);
      assert.equal(page.isClosed(), false);
    });
  }
  const shared = backends[0];
  await t.test("keeps an expired password out of the page after a slow username lookup", async () => {
    await page.goto(url);
    await page.evaluate(() => {
      document.querySelector("#user").addEventListener("input", () => {
        const request = new XMLHttpRequest();
        request.open("GET", "/username-lookup", false);
        request.send();
      });
    });
    const issuer = "process.stdout.write(JSON.stringify({value:process.env.LAB_VALUE,expires_at:new Date(Date.now()+2000).toISOString()}))";
    const expiring = config.replace('provider = "env"', 'provider = "command"')
      .replace('name = "LAB_VALUE"', 'output = "json"\nargv = ' + JSON.stringify([process.execPath, "-e", issuer]));
    const path = join(dir, "config.toml");
    await writeFile(path, expiring);
    try {
      const result = await invoke(dir, ["--with", "portal", ...shared]);
      assert.equal(result.code, 11, result.stderr);
      assert.match(result.stderr, /expired/);
      assert.deepEqual(await page.evaluate(() => window.results), {user:1, pass:0, submitted:0});
      assert.equal(await page.locator("#pass").inputValue().then(text => text.length), 0);
    } finally {
      await writeFile(path, config);
    }
  });
  const lookup = ["wait", ...shared, "--page-url", url, "--selector", "#pass"];
  const ready = join(dir, "ready");
  const release = join(dir, "release");
  const waitForPreflight = async () => {
    for (let attempt = 0; attempt < 120; attempt++) {
      try { await access(ready); return; }
      catch (error) { if (error.code !== "ENOENT") throw error; }
      await delay(50);
    }
    throw new Error("the test provider did not start");
  };
  await t.test("refuses a replacement input while resolving a command", async () => {
    await page.goto(url);
    const changed = await invoke(dir, lookup, {}, async () => {
      await waitForPreflight();
      await page.evaluate(() => {
        const pass = document.querySelector("#pass");
        pass.replaceWith(pass.cloneNode());
      });
      await writeFile(release, "");
    });
    assert.equal(changed.code, 8, changed.stderr);
    assert.match(changed.stderr, /target-changed/);
    await rm(ready);
    await rm(release);
  });
  await t.test("disconnects without submitting on timeout", async () => {
    await page.goto(url);
    const cancelled = await invoke(dir, [...lookup, "--timeout-ms", "1800"]);
    assert.equal(cancelled.code, 8, cancelled.stderr);
    assert.match(cancelled.stderr, /timeout/);
    await rm(ready, {force: true});
    assert.deepEqual(await page.evaluate(() => window.results), {user:0, pass:0, submitted:0});
  });
  if (process.platform !== "win32") {
    await t.test("cancels the connector and resolver together", async () => {
      await page.goto(url);
      const cancelled = await invoke(dir, lookup, {}, async child => {
        await waitForPreflight();
        child.kill("SIGTERM");
      });
      assert.equal(cancelled.code, 8, cancelled.stderr);
      assert.match(cancelled.stderr, /cancelled/);
      assert.deepEqual(await page.evaluate(() => window.results), {user:0, pass:0, submitted:0});
    });
  }
  await t.test("does not follow an endpoint redirect", async () => {
    let attempts = 0;
    const redirect = createServer();
    const port = await listen(redirect);
    redirect.on("upgrade", (req, socket) => {
      attempts++;
      if (req.url === "/forbidden") {
        socket.destroy();
        return;
      }
      socket.end("HTTP/1.1 302 Found\r\nLocation: ws://127.0.0.1:" + port + "/forbidden\r\nContent-Length: 0\r\n\r\n");
    });
    try {
      const result = await invoke(dir, ["--with","portal","--backend","playwright","--browser",family,"--endpoint","ws://127.0.0.1:" + port]);
      assert.equal(result.code, 8, result.stderr);
      assert.equal(attempts, 1, "a redirect must not open a second connection");
      assert.match(result.stderr, /connect-failed/);
      assert.equal(page.isClosed(), false);
    } finally { redirect.close(); }
  });
  await browser.unbind();
});
