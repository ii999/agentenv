# Shared browser sessions

The Playwright backend attaches to a browser that another client owns.
The CLI embeds `src/bridge.ts` and runs it with Node.js 24 or newer.
It needs a trusted `playwright-core` package matching the host's major
and minor version. The host must support `browser.bind()` (1.59 or later
in the 1.x series). CDP and native desktop filling work without Node.

## Use an existing browser

From the program that owns the browser, obtain a loopback WebSocket endpoint.
Keep the host connected until the CLI finishes. Avoid tracing, screenshots,
video, HAR capture and debug output during the operation.

```js
const { endpoint } = await browser.bind("portal", { host: "127.0.0.1", port: 0 });
```

Pass that endpoint as `--endpoint` and the matching family as `--browser`.
Use the absolute path to the trusted `playwright-core` directory for
`AGENTENV_PLAYWRIGHT_CORE`. The default is the `node_modules/playwright-core`
directory under the platform's default agentenv config directory. This
lookup ignores project files and `AGENTENV_FILE`. Only use a package you
trust with the credential. A browser server that creates isolated contexts
for each client will not expose the host's page.

```bash
agentenv credential fill --capabilities --json
agentenv credential fill --backend playwright --browser chromium \
  --endpoint "$SHARED_BROWSER_ENDPOINT" --with portal --json
```

The browser host can call `await browser.unbind()` when sharing is finished.
The CLI never creates a context, launches a browser, submits a form or exports
cookies. See [saved logins](../../README.md#saved-logins-and-allowed-destinations)
for the profile format and failure handling.

## Run the browser tests

From the repository root, build the CLI and install the pinned client and test
browsers. The lab creates disposable pages and supplies synthetic values.

```bash
cargo build --locked --features test-support --bin agentenv
pnpm --dir adapters/browser install --frozen-lockfile
pnpm --dir adapters/browser run check
pnpm --dir adapters/browser exec playwright-core install chromium firefox webkit
for browser in chromium firefox webkit; do
  AGENTENV_LAB_BROWSER="$browser" pnpm --dir adapters/browser test
done
```

To test a specific compatible browser binary, supply its absolute path in
`AGENTENV_LAB_EXECUTABLE`. To select a different CLI build, set
`AGENTENV_LAB_CLI`. The Chromium test also exercises native CDP on the same
local pages. Only the lab page observes its own input events.
