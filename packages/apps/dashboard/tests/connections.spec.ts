import { expect, test, type Page, type Route } from "@playwright/test";
import type { ConnectionView, Principal, Role } from "../src/api";

// Browser contract tests: only synthetic credentials, and all API traffic stays
// in these fixtures. Provider validation and tenant authority have server tests.
async function dashboard(page: Page, role: Role = "board") {
  const memberships = [
    { tenant: "alpha", tenant_name: "Alpha team", roles: [role] },
    { tenant: "beta", tenant_name: "Beta team", roles: [role] },
  ];
  const principal = (tenant: string): Principal => ({
    user_id: "fixture-user", tenant, roles: memberships.find((m) => m.tenant === tenant)!.roles,
    memberships, workspaces: [],
  });
  const state = {
    records: { alpha: [] as ConnectionView[], beta: [] as ConnectionView[] } as Record<string, ConnectionView[]>,
    calls: [] as { path: string; method: string; tenant: string; body: any }[],
    rejectWrite: 0,
    holdStatus: false,
    heldStatus: null as Route | null,
    holdSwitch: false,
    heldSwitch: null as Route | null,
    holdPolicy: false,
    heldPolicy: null as Route | null,
    connectionsEnabled: true,
    discordMessageContent: false,
  };
  await page.addInitScript(() => {
    if (!localStorage.getItem("everasync.token")) localStorage.setItem("everasync.token", "fixture-alpha");
    localStorage.setItem("theme", "light");
  });
  await page.route("**/healthz", (route) => route.fulfill({ json: { ok: true } }));
  await page.route("**/api/v1/**", async (route) => {
    const req = route.request();
    const path = new URL(req.url()).pathname;
    const method = req.method();
    const tenant = (req.headers().authorization ?? "Bearer fixture-alpha").replace("Bearer fixture-", "");
    const body = req.postDataJSON();
    state.calls.push({ path, method, tenant, body });
    if (path.endsWith("/auth/mode")) return route.fulfill({ json: {
      mode: "authenticated", provider: "oauth", supports_login: false,
      sso_providers: [{ id: "github", name: "GitHub" }],
      connections_enabled: state.connectionsEnabled, supports_tenant_creation: true,
    } });
    if (path.endsWith("/auth/me")) return route.fulfill({ json: principal(tenant) });
    if (path.endsWith("/auth/switch-tenant")) {
      if (state.holdSwitch) { state.heldSwitch = route; return; }
      return route.fulfill({ json: {
        token: `fixture-${body.tenant}`, principal: principal(body.tenant), expires_at: null,
      } });
    }
    if (path.endsWith("/tenants")) {
      memberships.push({ tenant: body.slug, tenant_name: body.display_name, roles: ["board"] });
      state.records[body.slug] = [];
      return route.fulfill({ status: 201, json: { token: `fixture-${body.slug}`, principal: principal(body.slug) } });
    }
    if (path.endsWith("/status")) {
      if (state.holdStatus) { state.heldStatus = route; return; }
      return route.fulfill({ json: { plugins: [] } });
    }
    if (path.startsWith("/api/v1/policies/")) {
      if (method === "GET") {
        if (state.holdPolicy) { state.heldPolicy = route; return; }
        return route.fulfill({ body: "null", contentType: "application/json" });
      }
      return route.fulfill({ status: 204 });
    }
    if (path === "/api/v1/connections" && method === "GET") return route.fulfill({ json: { connections: state.records[tenant] } });
    if (path.startsWith("/api/v1/connections") && method !== "GET" && state.rejectWrite) {
      return route.fulfill({ status: state.rejectWrite, json: { error: "Connection update rejected", required_role: "board" } });
    }
    if (path === "/api/v1/connections" && method === "POST") {
      const id = `connection-${state.records[tenant].length + 1}`;
      const record: ConnectionView = {
        id, provider: body.provider, label: body.label, enabled: body.enabled, settings: body.settings,
        revision: 1, credentials_configured: true, secret_fields: Object.keys(body.secrets),
        workspace: body.provider === "gauzy" ? null : body.provider === "discord" ? body.settings.guild_id : `T${state.records[tenant].length + 1}`,
        ingress_path: body.provider === "gauzy" ? null : `/ingress/connections/${id}`,
      };
      if (record.provider === "discord") record.settings.gateway_message_content_enabled = state.discordMessageContent;
      state.records[tenant].push(record);
      return route.fulfill({ status: 201, json: record });
    }
    const id = path.split("/")[4];
    const record = state.records[tenant]?.find((entry) => entry.id === id);
    if (record && path.endsWith("/test")) return route.fulfill({ json: { ok: true, workspace: record.workspace, message: "Connection verified" } });
    if (record && method === "PUT") {
      if (body.revision !== record.revision) return route.fulfill({ status: 409, json: { error: "stale revision" } });
      Object.assign(record, { ...body, revision: record.revision + 1 });
      if (record.provider === "discord" && (body.settings || body.enabled === true)) {
        record.settings.gateway_message_content_enabled = state.discordMessageContent;
      }
      delete (record as any).secrets;
      return route.fulfill({ json: record });
    }
    return route.fulfill({ status: 404, json: { error: "Not found" } });
  });
  await page.goto("/#connections");
  await expect(page.getByRole("heading", { name: "Connect your team’s tools" })).toBeVisible();
  return state;
}

async function addSlack(page: Page, label: string) {
  await page.getByRole("button", { name: "Add Slack", exact: true }).click();
  await expect(page.getByRole("heading", { name: "Add Slack connection" })).toBeFocused();
  await page.getByLabel("Connection name", { exact: true }).fill(label);
  await page.getByLabel(/^Bot token/).fill("synthetic-bot-token");
  await page.getByLabel(/^Signing secret/).fill("synthetic-signing-secret");
  await page.getByRole("button", { name: "Save connection" }).click();
  const card = page.getByRole("article", { name: `Slack connection: ${label}`, exact: true });
  await expect(card).toBeVisible();
  return card;
}

async function switchTo(page: Page, name: string) {
  await page.locator(".tenant-current").click();
  await page.getByRole("menuitem", { name: new RegExp(name) }).click();
  await expect(page.locator(".tenant-current")).toContainText(name);
}

test("multiple same-provider connections coexist with Discord; credentials stay write-only", async ({ page }) => {
  const state = await dashboard(page);
  const alpha = await addSlack(page, "Engineering Slack");
  await expect(alpha).toContainText("T1");
  await expect(alpha).toContainText("/ingress/connections/connection-1/events");
  await expect(alpha).toContainText("Disabled");
  await alpha.getByRole("button", { name: "Verify connection" }).click();
  await expect(alpha.getByRole("status")).toContainText("No chat messages were sent");
  await alpha.getByRole("button", { name: "Enable", exact: true }).click();
  await expect(alpha.getByRole("button", { name: "Disable", exact: true })).toBeEnabled();
  await addSlack(page, "Operations Slack");
  await page.getByRole("button", { name: "Add Discord", exact: true }).click();
  await page.getByLabel("Connection name", { exact: true }).fill("Design Discord");
  await page.getByLabel(/^Discord server ID/).fill("123456789012345678");
  await page.getByLabel(/^Discord application public key/).fill("a".repeat(64));
  await page.getByLabel(/^Bot token/).fill("synthetic-discord-token");
  await page.getByRole("button", { name: "Save connection" }).click();
  await expect(page.getByRole("article")).toHaveCount(3);
  await expect(page.getByRole("article", { name: "Discord connection: Design Discord" })).toContainText("Interactions only");
  await alpha.getByRole("button", { name: "Edit", exact: true }).click();
  await expect(page.getByLabel(/^Bot token/)).toHaveValue("");
  await expect(page.getByLabel(/^Bot token/)).toHaveAttribute("type", "password");
  await page.getByLabel("Connection name", { exact: true }).fill("Engineering renamed");
  await page.getByRole("button", { name: "Save connection" }).click();
  await expect(page.getByRole("article", { name: "Slack connection: Engineering renamed" })).toBeVisible();
  const edit = state.calls.findLast((call) => call.method === "PUT")!;
  expect(edit.body).not.toHaveProperty("secrets");
  expect(edit.body.revision).toBe(2);
  expect(await page.evaluate(() => JSON.stringify(localStorage))).not.toContain("synthetic-");
  await expect(page.locator('input[type="password"]')).toHaveCount(0);
  expect(state.records.alpha.map((record) => record.provider)).toEqual(["slack", "slack", "discord"]);
  expect(state.calls.filter((call) => call.path.endsWith("/test"))).toHaveLength(1);
});

test("Gauzy pairing selects explicit verified source connections and scopes", async ({ page }) => {
  const state = await dashboard(page);
  await addSlack(page, "Engineering Slack");
  await addSlack(page, "Operations Slack");
  await page.getByRole("button", { name: "Pair Gauzy" }).click();
  await page.getByLabel("Connection name", { exact: true }).fill("Product Gauzy");
  await page.getByLabel(/^Gauzy API URL/).fill("https://api.gauzy.example");
  await page.getByLabel(/^Gauzy web app URL/).fill("https://app.gauzy.example");
  await page.getByLabel(/^Gauzy tenant ID/).fill("gauzy-tenant");
  await page.getByLabel(/^Gauzy organization ID/).fill("gauzy-organization");
  await page.getByLabel(/^Gauzy integration ID/).fill("gauzy-integration");
  await page.getByLabel(/^API key/).fill("synthetic-key");
  await page.getByLabel(/^API secret/).fill("synthetic-secret");
  await page.getByRole("button", { name: "Save connection" }).click();
  await expect(page.getByRole("alert")).toContainText("Select at least one verified chat connection");
  await page.getByRole("checkbox", { name: /Engineering Slack/ }).check();
  await page.getByRole("button", { name: "Save connection" }).click();
  const card = page.getByRole("article", { name: "Ever Gauzy connection: Product Gauzy" });
  await expect(card).toBeVisible();
  expect(state.records.alpha[2].settings).toEqual({
    base_url: "https://api.gauzy.example", app_base_url: "https://app.gauzy.example",
    tenant_id: "gauzy-tenant", organization_id: "gauzy-organization", integration_id: "gauzy-integration",
    source_connection_ids: ["connection-1"],
  });
  await card.getByRole("button", { name: "Edit", exact: true }).click();
  await page.getByRole("radio", { name: "All verified connections in this tenant" }).check();
  await expect(page.getByText("Includes future verified Slack and Discord connections belonging to this tenant.")).toBeVisible();
  await page.getByRole("button", { name: "Save connection" }).click();
  await expect(card).toContainText("All verified chat connections in this tenant");
  expect(state.calls.findLast((call) => call.method === "PUT")!.body.settings).not.toHaveProperty("source_connection_ids");
});

test("Discord intent changes are reflected only after a saved provider verification", async ({ page }) => {
  const state = await dashboard(page);
  state.records.alpha.push({
    id: "discord-intent", provider: "discord", label: "Community", enabled: false,
    settings: { guild_id: "123456789012345678", public_key: "a".repeat(64), gateway_message_content_enabled: false },
    workspace: "123456789012345678", revision: 1, credentials_configured: true,
    secret_fields: ["bot_token"], ingress_path: "/ingress/connections/discord-intent",
  });
  await page.reload();
  const card = page.getByRole("article", { name: "Discord connection: Community" });
  await expect(card).toContainText("Interactions only");
  state.discordMessageContent = true; // Simulate enabling the intent in Discord.
  await card.getByRole("button", { name: "Verify connection" }).click();
  await expect(card.getByRole("status")).toContainText("No chat messages were sent");
  await expect(card).toContainText("Interactions only");
  await card.getByRole("button", { name: "Edit", exact: true }).click();
  await expect(page.getByLabel(/^Bot token/)).toHaveValue("");
  await page.getByRole("button", { name: "Save connection" }).click();
  await expect(card).toContainText("Message Content Intent configured");
  await expect(card).toContainText("Enable this connection to receive ordinary channel messages");
  await card.getByRole("button", { name: "Enable", exact: true }).click();
  await expect(card).toContainText("The connection receives ordinary channel messages");
  await card.getByRole("button", { name: "Disable", exact: true }).click();
  await expect(card).toContainText("Enable this connection to receive ordinary channel messages");
});

test("managed policies use the selected connection ID and reset across tenants", async ({ page }, testInfo) => {
  const state = await dashboard(page);
  await addSlack(page, "Engineering Slack");
  await addSlack(page, "Operations Slack");
  await page.getByRole("button", { name: "Policies", exact: true }).click();
  const selector = page.getByRole("combobox", { name: "Chat connection", exact: true });
  await expect(selector.locator('option[value="connection-2"]')).toHaveText("Operations Slack · Slack · T2");
  await selector.selectOption("connection-2");
  await page.getByLabel("Conversation", { exact: true }).fill("C-SHARED");
  await page.getByRole("button", { name: "Load", exact: true }).click();
  await expect(page.getByText("No stored policy for connection-2 / C-SHARED — showing defaults.")).toBeVisible();
  await page.getByRole("button", { name: "Save policy", exact: true }).click();
  await expect(page.getByText("Saved the policy for connection-2 / C-SHARED.")).toBeVisible();
  const calls = state.calls.filter((call) => call.path.startsWith("/api/v1/policies/"));
  expect(calls.map((call) => [call.method, call.path, call.tenant])).toEqual([
    ["GET", "/api/v1/policies/connection-2/C-SHARED", "alpha"],
    ["PUT", "/api/v1/policies/connection-2/C-SHARED", "alpha"],
  ]);
  await page.setViewportSize({ width: 320, height: 900 });
  await expect.poll(() => page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
  await page.screenshot({ path: testInfo.outputPath("policies-320.png"), fullPage: true });
  state.holdPolicy = true;
  await page.getByRole("button", { name: "Load", exact: true }).click();
  await expect.poll(() => state.heldPolicy !== null).toBe(true);
  await switchTo(page, "Beta team");
  await state.heldPolicy!.fulfill({ json: { enabled: false, nudge_delay_secs: 999 } });
  await expect(page.getByText("Add and verify a Slack or Discord connection in Connections first.")).toBeVisible();
  await expect(selector).toHaveValue("");
  await expect(selector.locator('option[value="connection-2"]')).toHaveCount(0);
  await expect(page.getByLabel("Conversation", { exact: true })).toHaveValue("");
  await expect(page.getByLabel("Nudge delay (seconds)", { exact: true })).toHaveValue("150");
  await expect(page.getByRole("button", { name: "Save policy", exact: true })).toBeDisabled();
});

test("static deployments keep explicit provider policy input", async ({ page }) => {
  const state = await dashboard(page);
  state.connectionsEnabled = false;
  await page.reload();
  await page.getByRole("button", { name: "Policies", exact: true }).click();
  await expect(page.getByLabel("Chat connection", { exact: true })).toHaveCount(0);
  await expect(page.getByLabel("Channel", { exact: true })).toHaveValue("slack");
  await page.getByLabel("Channel", { exact: true }).fill("discord");
  await page.getByLabel("Conversation", { exact: true }).fill("1234567890");
  await page.getByRole("button", { name: "Save policy", exact: true }).click();
  await expect(page.getByText("Saved the policy for discord / 1234567890.")).toBeVisible();
  expect(state.calls.findLast((call) => call.method === "PUT")!.path).toBe("/api/v1/policies/discord/1234567890");
});

test("tenant switches discard secret drafts and a late old-session 401 cannot end the new session", async ({ page }) => {
  const state = await dashboard(page);
  await addSlack(page, "Only Alpha");
  await page.getByRole("button", { name: "Add Discord", exact: true }).click();
  await page.getByLabel("Connection name", { exact: true }).fill("Unsaved Alpha");
  await page.getByLabel(/^Bot token/).fill("draft-secret-alpha");
  await switchTo(page, "Beta team");
  await expect(page.getByRole("heading", { name: "No connections yet" })).toBeVisible();
  await expect(page.locator('input[type="password"]')).toHaveCount(0);
  await expect(page.getByRole("article")).toHaveCount(0);
  await page.getByRole("button", { name: "Add Discord", exact: true }).click();
  await expect(page.getByLabel("Connection name", { exact: true })).toHaveValue("");
  await expect(page.getByLabel(/^Bot token/)).toHaveValue("");
  await switchTo(page, "Alpha team");
  await expect(page.getByRole("article", { name: "Slack connection: Only Alpha" })).toBeVisible();
  state.holdStatus = true;
  await page.getByRole("button", { name: "Status", exact: true }).click();
  await expect.poll(() => state.heldStatus !== null).toBe(true);
  await page.getByRole("button", { name: "Connections", exact: true }).click();
  await switchTo(page, "Beta team");
  await state.heldStatus!.fulfill({ status: 401, json: { error: "old session expired" } });
  await expect(page.getByRole("heading", { name: "No connections yet" })).toBeVisible();
  expect(await page.evaluate(() => localStorage.getItem("everasync.token"))).toBe("fixture-beta");
  expect(await page.evaluate(() => JSON.stringify(localStorage))).not.toContain("draft-secret-alpha");
});

test("read-only members can create their own tenant and adopt its reissued session", async ({ page }) => {
  const state = await dashboard(page, "viewer");
  await expect(page.getByText(/Your current access is read-only/)).toBeVisible();
  await expect(page.getByRole("button", { name: "Add Slack", exact: true })).toHaveCount(0);
  await page.locator(".tenant-current").click();
  await page.getByRole("menuitem", { name: "Create tenant" }).click();
  await expect(page.getByRole("dialog")).toBeVisible();
  await expect(page.getByLabel("Tenant name", { exact: true })).toBeFocused();
  await page.getByLabel("Tenant name", { exact: true }).fill("New team");
  await page.getByLabel(/^Tenant ID/).fill("new-team");
  await page.getByRole("button", { name: "Create tenant", exact: true }).click();
  await expect(page.getByRole("dialog")).toHaveCount(0);
  await expect(page.locator(".tenant-current")).toContainText("New team");
  await expect(page.getByRole("button", { name: "Add Slack", exact: true })).toBeVisible();
  expect(await page.evaluate(() => localStorage.getItem("everasync.token"))).toBe("fixture-new-team");
  expect(state.calls.find((call) => call.path === "/api/v1/tenants")!.body).toEqual({ slug: "new-team", display_name: "New team" });
  expect(state.calls.findLast((call) => call.path === "/api/v1/connections")!.tenant).toBe("new-team");
});

test("a delayed tenant switch cannot sign the user back in after sign-out", async ({ page }) => {
  const state = await dashboard(page);
  state.holdSwitch = true;
  await page.locator(".tenant-current").click();
  await page.getByRole("menuitem", { name: /Beta team/ }).click();
  await expect.poll(() => state.heldSwitch !== null).toBe(true);
  await page.getByRole("button", { name: "Sign out", exact: true }).click();
  await expect(page.getByRole("link", { name: "Continue with GitHub" })).toBeVisible();
  await state.heldSwitch!.fulfill({ json: {
    token: "fixture-beta", principal: { user_id: "fixture-user", tenant: "beta", roles: ["board"], memberships: [], workspaces: [] },
  } });
  await expect(page.getByText(/the session changed while switching tenants/)).toBeVisible();
  await expect(page.getByRole("link", { name: "Continue with GitHub" })).toBeVisible();
  expect(await page.evaluate(() => localStorage.getItem("everasync.token"))).toBeNull();
});

test("stale edits and refreshed server authority are actionable without overwriting saved records", async ({ page }) => {
  const state = await dashboard(page);
  const card = await addSlack(page, "Protected Slack");
  await card.getByRole("button", { name: "Edit", exact: true }).click();
  state.rejectWrite = 409;
  await page.getByLabel("Connection name", { exact: true }).fill("Stale name");
  await page.getByRole("button", { name: "Save connection" }).click();
  await expect(page.getByRole("alert")).toContainText("Close this editor, refresh the list");
  expect(state.records.alpha[0].label).toBe("Protected Slack");
  await page.getByRole("button", { name: "Cancel", exact: true }).first().click();
  state.rejectWrite = 403;
  await card.getByRole("button", { name: "Verify connection" }).click();
  await expect(card.getByRole("alert")).toContainText("needs the board role");
});

for (const width of [1440, 390, 320]) {
  test(`responsive connection controls and themes at ${width}px`, async ({ page }, testInfo) => {
    const errors: string[] = [];
    page.on("pageerror", (error) => errors.push(error.message));
    await page.setViewportSize({ width, height: 1000 });
    await dashboard(page);
    await addSlack(page, "Product team workspace with a longer name");
    for (const theme of ["light", "dark"]) {
      if (theme === "dark") await page.getByRole("button", { name: "Switch to dark theme" }).click();
      await expect(page.locator("html")).toHaveClass(theme === "dark" ? /dark/ : /^$/);
      expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
      await page.screenshot({ path: testInfo.outputPath(`connections-${width}-${theme}.png`), fullPage: true });
    }
    await page.getByRole("button", { name: "Pair Gauzy" }).click();
    await expect(page.getByRole("heading", { name: "Add Ever Gauzy connection" })).toBeFocused();
    expect(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth)).toBe(true);
    await page.screenshot({ path: testInfo.outputPath(`gauzy-editor-${width}.png`), fullPage: true });
    await page.keyboard.press("Tab");
    await expect(page.getByRole("button", { name: "Cancel", exact: true }).first()).toBeFocused();
    expect(errors).toEqual([]);
  });
}
