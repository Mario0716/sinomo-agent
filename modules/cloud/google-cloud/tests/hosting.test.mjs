import test from "node:test";
import assert from "node:assert/strict";
import { gunzipSync } from "node:zlib";
import { createHash } from "node:crypto";
import { Hosting, snapshot } from "../web/hosting.mjs";

const base = "https://firebasehosting.googleapis.com/v1beta1";
const upload =
  "https://upload-firebasehosting.googleapis.com/upload/sites/test-site/versions/v1/files";
const file = (path, text) => ({ path, blob: new Blob([text]) });
const ok = (data) =>
  new Response(data === undefined ? "" : JSON.stringify(data));
const owned = { labels: { "sinomo-publisher": "sites-v1" } };
function mock(handler) {
  return new Hosting("fixture-token", async (url, req) => {
    assert.equal(req.headers.Authorization, "Bearer fixture-token");
    assert.equal(req.redirect, "error");
    assert.equal(req.credentials, "omit");
    return handler(url, req);
  });
}
test("snapshot includes exact compressed bytes, stable revision and validated paths", async () => {
  const files = [
    file("index.html", "<img src='assets/test.png'>"),
    file("assets/test.png", "image"),
  ];
  const a = await snapshot(files),
    b = await snapshot(files.reverse());
  assert.equal(a.revision, b.revision);
  for (const [path, f] of a.files) {
    const bytes = Buffer.from(await f.gz.arrayBuffer());
    assert.equal(
      createHash("sha256").update(bytes).digest("hex"),
      a.manifest["/" + path],
    );
    assert.deepEqual(gunzipSync(bytes), Buffer.from(await f.raw.arrayBuffer()));
  }
  for (const path of [
    "../index.html",
    "/index.html",
    "dir/../x.png",
    ".git/config.json",
    "asset%2f.js",
    "a\\b.css",
    "firebase.json",
    ".env.json",
  ]) {
    await assert.rejects(snapshot([file(path, "")]), /Unsupported/);
  }
  await assert.rejects(snapshot([file("a.html", "")]), /index.html/);
  await assert.rejects(
    snapshot([file("index.html", ""), file("index.html", "")]),
    /Duplicate/,
  );
});
test("release follows missing-file upload and finalization; retries converge; take-down is scoped", async () => {
  const draft = await snapshot([
    file("index.html", "Hello"),
    file("pic.png", "image"),
  ]);
  const hash = draft.manifest["/pic.png"];
  let live = null,
    uploads = 0,
    releases = 0,
    finalized = false;
  const api = mock(async (url, req) => {
    if (url === base + "/projects/123/sites/test-site") return ok(owned);
    if (req.method === "GET" && url.endsWith("/channels/live"))
      return ok({ release: live });
    if (url.endsWith("/versions"))
      return ok({ name: "sites/test-site/versions/v1" });
    if (url.endsWith(":populateFiles")) {
      assert.deepEqual(JSON.parse(req.body).files, draft.manifest);
      return ok({ uploadUrl: upload, uploadRequiredHashes: [hash] });
    }
    if (url === upload + "/" + hash) {
      uploads++;
      assert.equal(
        gunzipSync(Buffer.from(await req.body.arrayBuffer())).toString(),
        "image",
      );
      return ok();
    }
    if (req.method === "PATCH") {
      assert.equal(uploads, 1);
      finalized = true;
      return ok({ name: "sites/test-site/versions/v1", status: "FINALIZED" });
    }
    if (url.includes("/releases?versionName=")) {
      assert.ok(finalized);
      releases++;
      live = { name: "sites/test-site/releases/1", ...JSON.parse(req.body) };
      return ok(live);
    }
    if (url.endsWith("/releases")) {
      live = { name: "sites/test-site/releases/2", ...JSON.parse(req.body) };
      assert.equal(live.type, "SITE_DISABLE");
      return ok(live);
    }
    assert.fail(url);
  });
  await api.publish("123", "test-site", draft, null);
  await api.publish("123", "test-site", draft, null);
  assert.equal(releases, 1);
  await assert.rejects(api.takeDown("123", "test-site", "stale"), /changed/);
  await api.takeDown("123", "test-site", live.name);
  await api.takeDown("123", "test-site", live.name);
});
test("failed uploads, unexpected destinations, and unrelated sites cannot create a release", async () => {
  const draft = await snapshot([file("index.html", "ok")]);
  for (const failure of ["upload", "origin", "foreign"]) {
    const calls = [];
    const api = mock((url, req) => {
      calls.push(url);
      if (url.includes("/projects/"))
        return ok(failure === "foreign" ? {} : owned);
      if (req.method === "GET") return ok({});
      if (url.endsWith("/versions"))
        return ok({ name: "sites/test-site/versions/v1" });
      if (url.endsWith(":populateFiles"))
        return ok({
          uploadUrl:
            failure === "origin" ? "https://example.org/collect" : upload,
          uploadRequiredHashes: Object.values(draft.manifest),
        });
      if (url.startsWith(upload)) return new Response("", { status: 503 });
      assert.fail(url);
    });
    await assert.rejects(api.publish("123", "test-site", draft, null));
    assert.ok(
      calls.every(
        (url) => !url.includes("versionName=") && !url.includes("example.org"),
      ),
    );
  }
});

test("a lost release response is reconciled through the live channel", async () => {
  const api = mock((url, req) => {
    if (req.method === "POST")
      throw new TypeError("connection closed after commit");
    assert.ok(url.endsWith("/channels/live"));
    return ok({
      release: { version: { name: "sites/test-site/versions/v1" } },
    });
  });
  await api.release("test-site", base + "/sites/test-site/releases", {}, (r) =>
    r?.version?.name.endsWith("/v1"),
  );
  await assert.rejects(
    api.release(
      "test-site",
      base + "/sites/test-site/releases",
      {},
      (r) => r?.type === "SITE_DISABLE",
    ),
    /outcome is unconfirmed/,
  );
});
