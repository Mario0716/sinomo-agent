// Desktop panel workflow with intercepted Firebase and desktop OAuth endpoints.
import assert from "node:assert/strict";
import http from "node:http";
import { readFile, mkdtemp, writeFile, rm } from "node:fs/promises";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { withGrants } from "../agent/grants.mjs";
import { Hosting } from "../web/hosting.mjs";
import { createHash } from "node:crypto";
const { chromium } = await import(
  process.env.PLAYWRIGHT_MODULE || "playwright"
);
const get = (path) => readFile(new URL(path, import.meta.url), "utf8");
const html = (await get("../web/dashboard.html")).replace(
  "/* HOSTING_MODULE */",
  await get("../web/hosting.mjs"),
);
let approved = null,
  challenge;
const dir = await mkdtemp(join(tmpdir(), "sinomo-dashboard-"));
const clientId = "fixture.apps.googleusercontent.com";
await writeFile(
  join(dir, "desktop-oauth-client.json"),
  JSON.stringify({ installed: { client_id: clientId } }),
);
const rows = new Map(),
  live = new Map();
let offlinePrompt = false;
function nodeModule() {
  const run = (fn) =>
    withGrants(dir, "cluster-fixture", Hosting, fn, async (url, opts) => {
      const path = new URL(url).pathname;
      if (url === "https://oauth2.googleapis.com/token") {
        if (opts.body.get("grant_type") === "refresh_token") {
          assert.equal(opts.body.get("refresh_token"), "node-private-refresh");
          return Response.json({
            access_token: "node-access",
            expires_in: 3600,
          });
        }
        assert.equal(opts.body.get("code"), "test-code");
        assert.equal(
          createHash("sha256")
            .update(opts.body.get("code_verifier"))
            .digest("base64url"),
          challenge,
        );
        return Response.json({
          access_token: "node-access",
          refresh_token: "node-private-refresh",
        });
      }
      assert.equal(opts.headers.Authorization, "Bearer node-access");
      const site = path.match(/\/sites\/([^/]+)/)[1];
      if (path.endsWith("/channels/live"))
        return Response.json({ release: live.get(site) });
      return Response.json(rows.get(site));
    });
  return {
    control: (input) => run((g) => g.control(input)),
    agent: (op, input) => run((g) => g.agent(op, input)),
  };
}
const server = http.createServer(async (req, res) => {
  const path = req.url;
  if (path === "/p/control" && req.method === "POST") {
    let data = "";
    for await (const chunk of req) data += chunk;
    try {
      const result = await nodeModule().control(JSON.parse(data));
      if (JSON.parse(data).action === "status") result.nodeId = "test-node";
      assert.doesNotMatch(
        JSON.stringify(result),
        /node-private-refresh|node-access/,
      );
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify(result));
    } catch (e) {
      res.writeHead(400);
      res.end(JSON.stringify({ error: e.message }));
    }
    return;
  }
  let body = {
    "/p/": html,
    "/p/client": JSON.stringify({
      client_id: "fixture.apps.googleusercontent.com",
      client_secret: "desktop",
    }),
    "/p/context": '{"owner":"cluster-fixture"}',
    "/p/alive": "ok",
  }[path];
  if (path.startsWith("/p/authorization/")) {
    if (path.split("/").pop() === approved) {
      body = JSON.stringify({ state: approved, code: "test-code" });
      approved = null;
    } else {
      res.writeHead(204);
      res.end();
      return;
    }
  }
  res.writeHead(body === undefined ? 404 : 200, {
    "Content-Type": path === "/p/" ? "text/html" : "application/json",
    "Cache-Control": "no-store",
  });
  res.end(body);
});
await new Promise((ok) => server.listen(0, "127.0.0.1", ok));
let browser;
try {
  const root = "http://127.0.0.1:" + server.address().port;
  browser = await chromium.launch({
    executablePath: process.env.CHROMIUM_BIN || undefined,
  });
  const ctx = await browser.newContext();
  const page = await ctx.newPage();
  page.setDefaultTimeout(8000);
  const writes = [];
  function site(name, owner, type = "USER_SITE") {
    const labels = { "sinomo-publisher": "sites-v1" };
    if (owner)
      Object.assign(labels, {
        "sinomo-owner": owner,
        "sinomo-resource": "id-" + name,
      });
    rows.set(name, { name: "projects/123/sites/" + name, labels, type });
    live.set(name, {
      name: "sites/" + name + "/releases/r1",
      type: "DEPLOY",
      version: { name: "sites/" + name + "/versions/v1" },
    });
  }
  site("report-example", "cluster-fixture");
  site("project-default", "cluster-fixture", "DEFAULT_SITE");
  site("old-site", null);
  site("other", "cluster-other");
  let failList = false;
  await ctx.route("https://**/*", async (route) => {
    const req = route.request(),
      url = new URL(req.url()),
      method = req.method(),
      path = url.pathname;
    const reply = (json, status = 200) => route.fulfill({ status, json });
    if (url.hostname === "accounts.google.com") {
      offlinePrompt = url.searchParams.get("access_type") === "offline";
      if (offlinePrompt)
        assert.match(url.searchParams.get("prompt"), /consent/);
      challenge = url.searchParams.get("code_challenge");
      assert.equal(url.searchParams.get("redirect_uri"), root + "/");
      approved = url.searchParams.get("state");
      return reply({});
    }
    if (url.hostname === "oauth2.googleapis.com") {
      const form = new URLSearchParams(req.postData());
      assert.equal(
        createHash("sha256")
          .update(form.get("code_verifier"))
          .digest("base64url"),
        challenge,
      );
      return reply({ access_token: "fixture" });
    }
    assert.equal(req.headers().authorization, "Bearer fixture");
    if (method !== "GET") writes.push(method + " " + path);
    if (url.hostname === "firebase.googleapis.com")
      return reply({
        results: [
          { projectNumber: "123", projectId: "demo", displayName: "Demo" },
        ],
      });
    if (path === "/v1beta1/projects/123/sites")
      return failList
        ? reply({ error: { message: "Test connection expired" } }, 401)
        : reply({ sites: [...rows.values()] });
    const name = path.match(/\/sites\/([^/]+)/)[1];
    if (path.startsWith("/v1beta1/projects/123/sites/")) {
      if (method === "PATCH") {
        rows.get(name).labels = req.postDataJSON().labels;
        return reply(rows.get(name));
      }
      if (method === "DELETE") {
        rows.delete(name);
        return reply({});
      }
      return rows.has(name) ? reply(rows.get(name)) : reply({}, 404);
    }
    if (path.endsWith("/channels/live/releases"))
      return reply({
        releases: [{ version: { name: "sites/" + name + "/versions/v1" } }],
      });
    if (path.endsWith("/channels/live"))
      return reply({ release: live.get(name) });
    if (method === "POST" && path.endsWith("/releases")) {
      live.set(name, {
        ...req.postDataJSON(),
        name: "sites/" + name + "/releases/" + writes.length,
        version: { name: url.searchParams.get("versionName") },
      });
      return reply(live.get(name));
    }
    throw new Error("Unexpected " + path);
  });
  await page.goto(root + "/p/");
  await page.getByRole("button", { name: "Connect Google" }).click();
  const row = (name) =>
    page
      .locator("#rows article")
      .filter({ has: page.getByText(name, { exact: true }) });
  await row("report-example").getByText("Live", { exact: true }).waitFor();
  assert.equal(await row("other").count(), 0);
  assert.equal(await row("project-default").getByText("Delete…").count(), 0);
  await row("report-example").getByText("Take offline").click();
  await page.locator("#cancel").click();
  assert.equal(writes.length, 0);
  await row("report-example").getByText("Take offline").click();
  await page.locator("#apply").click();
  await row("report-example").getByText("Offline", { exact: true }).waitFor();
  await row("report-example").getByText("Restore").click();
  await page.locator("#apply").click();
  await row("report-example").getByText("Live", { exact: true }).waitFor();
  await row("old-site").getByText("Adopt site").click();
  await page.locator("#apply").click();
  await row("old-site").getByText("Delete…").click();
  assert.equal(await page.locator("#apply").isDisabled(), true);
  await page.locator("#typed").fill("old-site");
  await page.locator("#apply").click();
  await row("old-site").waitFor({ state: "detached" });
  await row("report-example").getByText("Agent access…").click();
  assert.equal(
    await page.locator('#delegate input[value="delete"]').isChecked(),
    false,
  );
  await page.locator('#delegate input[value="offline"]').check();
  await page.locator("#grantPrepare").click();
  await page.locator("#grantAuthorize").click();
  await page.locator("#grants").getByText("Revoke access").waitFor();
  assert.equal(offlinePrompt, true);
  assert.deepEqual((await nodeModule().agent("list", {})).grants[0].actions, [
    "inspect",
    "offline",
  ]);
  failList = true;
  await page.locator("#refresh").click();
  await page.getByText(/Test connection expired/).waitFor();
  assert.equal(
    await row("report-example").getByText("Take offline").isDisabled(),
    true,
  );
  await page.getByRole("button", { name: "Reconnect Google" }).waitFor();
  await page.close();
  const target = {
    site: "report-example",
    project: "123",
    identity: "id-report-example",
  };
  assert.equal((await nodeModule().agent("inspect", target)).live, true);
  const fresh = await ctx.newPage();
  await fresh.goto(root + "/p/");
  await fresh.locator("#grants").getByText("Revoke access").click();
  await fresh.locator("#apply").click();
  await fresh.getByText("No unattended site grants on this node.").waitFor();
  await assert.rejects(
    nodeModule().agent("inspect", target),
    /No active grant/,
  );
  console.log(
    "Passed: manual inventory, ownership filtering, take-down, restore, adoption, confirmed deletion, stale inventory, unattended access after panel closure, and revocation from a signed-out panel.",
  );
} finally {
  await browser?.close();
  server.close();
  await rm(dir, { recursive: true, force: true });
}
