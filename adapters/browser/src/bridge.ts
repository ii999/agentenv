// The CLI embeds this file and supplies only framed input on a private pipe.
// Exceptions from the browser, the page and the Node runtime are never forwarded.
import { once } from "node:events";
import { randomUUID } from "node:crypto";
import { createServer, request } from "node:http";
import { createRequire } from "node:module";
import type { Browser, ElementHandle, Frame, Page } from "playwright-core";

type Request = {
  core: string;
  family: "chromium" | "firefox" | "webkit";
  endpoint: string;
  page: string;
  ignoreQuery: boolean;
  context: number | null;
  frames: string[];
  selector: string;
  origins: string[] | null;
  username: { field: string; text: string } | null;
  timeout: number;
};

type ElementRef = ElementHandle<HTMLElement | SVGElement>;
type Target = { page: Page; frames: Frame[]; field: ElementRef; user?: ElementRef };
class Failure extends Error {}

function fail(reason: string): never {
  throw new Failure(reason);
}

const input = process.stdin[Symbol.asyncIterator]();
let buffered = Buffer.alloc(0);
async function receive(limit: number): Promise<Buffer> {
  let size: number | undefined;
  while (true) {
    if (size === undefined && buffered.length >= 4) {
      size = buffered.readUInt32BE();
      if (!size || size > limit) fail("delivery-failed");
      buffered = buffered.subarray(4);
    }
    if (size !== undefined && buffered.length >= size) {
      const bytes = buffered.subarray(0, size);
      buffered = buffered.subarray(size);
      return bytes;
    }
    const part = await input.next();
    if (part.done) fail("cancelled");
    buffered = Buffer.concat([buffered, part.value]);
  }
}

async function reply(status: string) {
  await new Promise<void>((resolve, reject) => {
    process.stdout.write(status + "\n", error => error ? reject(error) : resolve());
  });
}

// Playwright follows HTTP redirects. Relay one upgrade only, refusing all
// redirects so the endpoint cannot move this connection off loopback.
async function localEndpoint(endpoint: string): Promise<string> {
  const destination = new URL(endpoint);
  const path = "/" + randomUUID();
  const server = createServer((_req, response) => response.writeHead(400).end());
  server.on("upgrade", (incoming, socket, head) => {
    if (incoming.url !== path) { socket.destroy(); return; }
    server.close();
    const outgoing = request({
      hostname: destination.hostname.replace(/^\[|\]$/g, ""),
      port: destination.port || "80",
      path: destination.pathname + destination.search,
      headers: { ...incoming.headers, host: destination.host },
      agent: false,
    });
    socket.on("error", () => outgoing.destroy());
    outgoing.on("error", () => socket.destroy());
    outgoing.on("response", response => { response.destroy(); socket.destroy(); });
    outgoing.on("upgrade", (response, upstream, prefix) => {
      if (response.statusCode !== 101) { upstream.destroy(); socket.destroy(); return; }
      upstream.on("error", () => socket.destroy());
      upstream.on("close", () => socket.destroy());
      socket.on("close", () => upstream.destroy());
      socket.write("HTTP/1.1 101 Switching Protocols\r\n");
      for (let i = 0; i < response.rawHeaders.length; i += 2) {
        socket.write(response.rawHeaders[i] + ": " + response.rawHeaders[i + 1] + "\r\n");
      }
      socket.write("\r\n");
      if (prefix.length) socket.write(prefix);
      if (head.length) upstream.write(head);
      socket.pipe(upstream).pipe(socket);
    });
    outgoing.end();
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const address = server.address();
  if (!address || typeof address === "string") fail("connect-failed");
  return "ws://127.0.0.1:" + address.port + path;
}

function matches(url: string, req: Request) {
  if (!req.ignoreQuery) return req.page === url;
  const a = new URL(url);
  const b = new URL(req.page);
  return a.origin === b.origin && a.pathname === b.pathname;
}

async function select(frame: Frame, selector: string, kind: "frame" | "target") {
  const elements = await frame.$$("css=" + selector);
  if (elements.length !== 1) fail(kind + (elements.length ? "-ambiguous" : "-absent"));
  const element = elements[0]!;
  if ((await element.ownerFrame()) !== frame) fail("target-changed");
  return element;
}

async function field(frame: Frame, selector: string) {
  const element = await select(frame, selector, "target");
  if (!await element.evaluate(node =>
    node instanceof HTMLTextAreaElement ||
    (node instanceof HTMLInputElement && ["email","number","password","search","tel","text","url"].includes(node.type)) ||
    (node instanceof HTMLElement && node.isContentEditable)
  )) fail("target-unfillable");
  if (!await element.isVisible()) fail("target-hidden");
  if (!await element.isEnabled()) fail("target-disabled");
  if (!await element.isEditable()) fail("target-readonly");
  return element;
}

async function inspect(browser: Browser, req: Request): Promise<Target> {
  const all = browser.contexts();
  const contexts = req.context === null ? all : all.slice(req.context, req.context + 1);
  if (req.context !== null && contexts.length === 0) fail("context-absent");
  const pages = contexts.flatMap(context => context.pages()).filter(page => matches(page.url(), req));
  if (pages.length !== 1) fail(pages.length ? "page-ambiguous" : "page-absent");
  const page = pages[0]!;
  if (page.video() || all.some(c => c.pages().some(p => p.url().startsWith("devtools://")))) {
    fail("recording-conflict");
  }
  let frame = page.mainFrame();
  const frames = [frame];
  for (const selector of req.frames) {
    const next = await (await select(frame, selector, "frame")).contentFrame();
    if (!next || next.parentFrame() !== frame) fail("frame-invalid");
    frames.push(next);
    frame = next;
  }
  if (req.origins) {
    for (const item of frames) {
      if (!req.origins.includes(new URL(item.url()).origin) ||
          !req.origins.includes(await item.evaluate(() => globalThis.origin))) fail("permission");
    }
  }
  const target: Target = { page, frames, field: await field(frame, req.selector) };
  if (req.username) {
    target.user = await field(frame, req.username.field);
    if (await same(target.field, target.user)) fail("target-ambiguous");
  }
  return target;
}

async function same(first: ElementRef, second: ElementRef) {
  return first.evaluate((node, other) => node === other && node.isConnected, second);
}

async function revalidate(browser: Browser, req: Request, target: Target) {
  const current = await inspect(browser, req);
  if (current.page !== target.page || current.frames.some((f, i) => f !== target.frames[i]) ||
      !await same(target.field, current.field) ||
      (target.user && (!current.user || !await same(target.user, current.user)))) fail("target-changed");
}

let browser: Browser | undefined;
let phase = "backend-unavailable";
let status = "delivered";
try {
  const req: Request = JSON.parse((await receive(1 << 20)).toString("utf8"));
  if (Number.parseInt(process.versions.node, 10) < 24) fail("version-unsupported");
  const require = createRequire(import.meta.url);
  const pw: typeof import("playwright-core") = require(req.core);
  phase = "connect-failed";
  const endpoint = await localEndpoint(req.endpoint);
  browser = await pw[req.family].connect(endpoint, { timeout: req.timeout });
  if (browser.browserType().name() !== req.family) fail("version-unsupported");
  phase = "target-absent";
  const target = await inspect(browser, req);
  await reply("prepared");
  if ((await receive(1))[0] !== 1) fail("cancelled");
  phase = "target-changed";
  await revalidate(browser, req, target);
  await reply("ready");
  if (target.user && req.username) {
    if ((await receive(1))[0] !== 2) fail("cancelled");
    phase = "delivery-failed";
    await target.user.fill(req.username.text, { timeout: req.timeout });
    phase = "target-changed";
    await revalidate(browser, req, target);
    await reply("username-filled");
  }
  const bytes = await receive(8192);
  try {
    phase = "delivery-failed";
    await target.field.fill(bytes.toString("utf8"), { timeout: req.timeout });
  } finally {
    bytes.fill(0);
  }
} catch (error) {
  status = error instanceof Failure ? error.message : phase;
} finally {
  try { await browser?.close(); } catch { status = "cleanup-unconfirmed"; }
  await reply(status);
  process.exit(0);
}
