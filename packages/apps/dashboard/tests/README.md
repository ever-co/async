# Dashboard browser checks

From the repository root:

```sh
pnpm --filter @ever-async/dashboard exec playwright install --with-deps chromium
pnpm --filter @ever-async/dashboard typecheck
pnpm --filter @ever-async/dashboard build
pnpm --filter @ever-async/dashboard test:browser
```

The tests start the built dashboard on port 4178 and intercept its API requests.
They use synthetic credentials and never contact a chat provider or a live
Async tenant. Provider validation, encryption, authorization, and database
isolation need the Rust API and storage suites as well.

To use an existing Chromium-compatible browser, set
`PLAYWRIGHT_CHROMIUM_EXECUTABLE_PATH` to its executable path before running the
tests. Screenshots and failure traces are written to the ignored
`.cache/browser-results` directory. CI retains these as a job artifact.
