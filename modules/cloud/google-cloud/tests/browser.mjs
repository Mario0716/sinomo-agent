// Opt-in browser acceptance. All Google traffic is intercepted; no cloud account is used.
import assert from "node:assert/strict";
import http from "node:http";
import { nativeFixture } from "./native-fixture.mjs";
import { readFile } from "node:fs/promises";
import { createHash } from "node:crypto";
import { gunzipSync } from "node:zlib";
const { chromium } = await import(
  process.env.PLAYWRIGHT_MODULE || "playwright"
);
const get = (path) => readFile(new URL(path, import.meta.url), "utf8");
const pageHtml = (await get("../web/publications.html")).replace(
  "/* HOSTING_MODULE */",
  await get("../web/hosting.mjs"),
);
const callback = await get(
  "../../../../crates/sinomo-app/assets/browser-document/oauth-return.html",
);
const draft = (heading) => ({
  format: "sinomo-site-v1",
  title: "Quarterly report",
  files: [
    {
      path: "index.html",
      text:
        "<h1>" +
        heading +
        '</h1><img src="assets/dot.svg"><script>parent.bad=true</script>',
    },
    {
      path: "assets/dot.svg",
      text: '<svg xmlns="http://www.w3.org/2000/svg" width="10" height="10"><circle r="5" cx="5" cy="5"/></svg>',
    },
  ],
});
let native;
const server = http.createServer((req, res) => {
  if (
    req.method === "POST" &&
    ["/doc/control", "/doc/upload"].includes(req.url)
  )
    return native.relay(req, res);
  const path = req.url.split("?")[0];
  const body = {
    "/doc/": pageHtml,
    "/doc/client": JSON.stringify({
      client_id: "fixture.apps.googleusercontent.com",
      client_secret: "desktop-fixture",
    }),
    "/doc/selected": JSON.stringify(draft("First revision")),
    "/doc/alive": "ok",
    "/doc/context": JSON.stringify({ owner: "cluster-test" }),
    "/": callback,
  }[path];
  res.writeHead(body === undefined ? 404 : 200, {
    "Content-Type": path.endsWith("/")
      ? "text/html; charset=utf-8"
      : "application/json",
    "Cache-Control": "no-store",
    "Content-Security-Policy":
      "default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; connect-src 'self'; frame-src 'self'; img-src data: blob:; font-src data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
  });
  res.end(body);
});
await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
let browser;
try {
  browser = await chromium.launch({
    executablePath: process.env.CHROMIUM_BIN || undefined,
  });
  const ctx = await browser.newContext();
  const page = await ctx.newPage();
  page.setDefaultTimeout(10000);
  const origin = "http://127.0.0.1:" + server.address().port;
  const sites = new Map(),
    blocks = new Map(),
    versions = new Map();
  let challenge,
    live,
    releases = 0;
  await ctx.route("https://**/*", async (route) => {
    const req = route.request(),
      url = new URL(req.url());
    const reply = (body, status = 200) => route.fulfill({ status, json: body });
    if (url.hostname === "accounts.google.com") {
      challenge = url.searchParams.get("code_challenge");
      assert.equal(url.searchParams.get("redirect_uri"), origin + "/");
      return route.fulfill({
        status: 302,
        headers: {
          Location:
            origin + "/?code=fixture&state=" + url.searchParams.get("state"),
        },
      });
    }
    throw new Error("Unexpected browser network request " + url);
  });
  native = await nativeFixture(
    "cluster-test",
    async (url, method, headers, body, reply) => {
      if (url.pathname === "/token") {
        const form = new URLSearchParams(body.toString());
        assert.equal(form.get("client_secret"), "desktop-fixture");
        assert.equal(
          createHash("sha256")
            .update(form.get("code_verifier"))
            .digest("base64url"),
          challenge,
        );
        return reply({ access_token: "fixture-access" });
      }
      assert.equal(headers.authorization, "Bearer fixture-access");
      if (url.pathname === "/projects")
        return reply({
          results: [
            {
              projectNumber: "123",
              projectId: "test-project",
              displayName: "Test project",
            },
          ],
        });
      if (url.pathname === "/v1beta1/projects/123/sites") {
        if (method === "GET") return reply({ sites: [...sites.values()] });
        const name = url.searchParams.get("siteId");
        sites.set(name, {
          name: "projects/123/sites/" + name,
          labels: JSON.parse(body).labels,
        });
        return reply(sites.get(name));
      }
      if (url.pathname.startsWith("/v1beta1/projects/123/sites/"))
        return reply(sites.get(url.pathname.split("/").pop()));
      if (url.pathname.endsWith("/channels/live"))
        return reply({ release: live });
      const name = "sites/report-example/versions/v" + (releases + 1);
      if (url.pathname.endsWith("/versions")) return reply({ name });
      if (url.pathname.endsWith(":populateFiles")) {
        const files = JSON.parse(body).files;
        versions.set(name, files);
        return reply({
          uploadUrl: url.origin + "/upload/" + name + "/files",
          uploadRequiredHashes: Object.values(files).filter(
            (h) => !blocks.has(h),
          ),
        });
      }
      if (url.pathname.startsWith("/upload/")) {
        const bytes = body,
          hash = url.pathname.split("/").pop();
        assert.equal(createHash("sha256").update(bytes).digest("hex"), hash);
        blocks.set(hash, gunzipSync(bytes));
        return reply(Buffer.from("OK"));
      }
      if (method === "PATCH") return reply({ name, status: "FINALIZED" });
      if (url.pathname.endsWith("/releases")) {
        releases++;
        live = {
          ...JSON.parse(body),
          name: "sites/report-example/releases/" + releases,
          version: { name: url.searchParams.get("versionName") },
        };
        return reply(live);
      }
      throw new Error("Unexpected cloud request " + method + " " + url);
    },
  );
  const publicCtx = await browser.newContext();
  await publicCtx.route("https://report-example.web.app/**", (route) => {
    assert.equal(route.request().headers().authorization, undefined);
    const path = new URL(route.request().url()).pathname;
    const buffer =
      live &&
      live.type !== "SITE_DISABLE" &&
      blocks.get(
        versions.get(live.version.name)[path === "/" ? "/index.html" : path],
      );
    return route.fulfill({
      status: buffer ? 200 : 404,
      contentType: path.endsWith(".svg") ? "image/svg+xml" : "text/html",
      body: buffer || "Offline",
    });
  });
  const visitor = await publicCtx.newPage();
  await page.goto(origin + "/doc/");
  await page.frameLocator("#preview").getByText("First revision").waitFor();
  assert.equal(
    await page
      .frameLocator("#preview")
      .locator("img")
      .evaluate((img) => img.naturalWidth),
    10,
  );
  assert.equal(await page.evaluate(() => window.bad), undefined);
  await page.getByRole("button", { name: "Connect Google" }).click();
  await page
    .locator("#project option[value='123']")
    .waitFor({ state: "attached" });
  await page.locator("#slug").fill("report-example");
  await page.locator("#publish").click();
  await page.locator("#cancel").click();
  assert.equal(sites.size, 0);
  await page.locator("#publish").click();
  await page.locator("#approve").click();
  await page.getByText("Site published.", { exact: true }).waitFor();
  assert.equal(
    (await visitor.goto("https://report-example.web.app/")).status(),
    200,
  );
  await visitor.getByText("First revision").waitFor();
  await page.locator("#file").setInputFiles({
    name: "report.sinomo-site.json",
    mimeType: "application/json",
    buffer: Buffer.from(JSON.stringify(draft("Updated revision"))),
  });
  await page.bringToFront();
  await page.frameLocator("#preview").getByText("Updated revision").waitFor();
  await page.locator("#publish").click();
  await page.locator("#approve").click();
  await page.getByText("Site published.", { exact: true }).waitFor();
  await page.close();
  await visitor.reload();
  await visitor.getByText("Updated revision").waitFor();
  const manager = await ctx.newPage();
  await manager.goto(origin + "/doc/");
  await manager.locator("#connect").click();
  await manager.locator("#site").selectOption("report-example");
  await manager.locator("#down").click();
  await manager.locator("#approve").click();
  await manager.getByText("Site taken down.", { exact: true }).waitFor();
  assert.equal((await visitor.reload()).status(), 404);
  console.log(
    "Passed: browser OAuth PKCE, private preview with image, explicit approval, publication, stable URL update, signed-out read after closing manager, and take-down (mock Google services).",
  );
} finally {
  await browser?.close();
  server.close();
  await native?.close();
}
