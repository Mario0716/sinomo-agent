import test from "node:test";
import { spawn } from "node:child_process";
import { once } from "node:events";
import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import {
  mkdtempSync,
  readFileSync,
  writeFileSync,
  rmSync,
  statSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { withGrants } from "../agent/grants.mjs";
import { Hosting } from "../web/hosting.mjs";

function fixture(t) {
  const dir = mkdtempSync(join(tmpdir(), "sinomo-site-grant-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const clientId = "test.apps.googleusercontent.com",
    owner = "cluster-test";
  writeFileSync(
    join(dir, "desktop-oauth-client.json"),
    JSON.stringify({
      installed: { client_id: clientId, client_secret: "client-secret" },
    }),
  );
  const target = { project: "123", site: "report", identity: "id-report" };
  const version = "sites/report/versions/v1",
    release = (n) => "sites/report/releases/" + n;
  const site = {
    name: "projects/123/sites/report",
    type: "USER_SITE",
    labels: {
      "sinomo-owner": owner,
      "sinomo-resource": target.identity,
      "sinomo-publisher": "sites-v1",
    },
  };
  const f = {
    target,
    site,
    dir,
    owner,
    release,
    version,
    time: 100000,
    renewals: 0,
    writes: 0,
    current: { name: release(1), type: "DEPLOY", version: { name: version } },
    present: true,
  };
  const json = (value, status = 200) => Response.json(value, { status });
  async function transport(url, opts) {
    const u = new URL(url);
    if (u.host === "oauth2.googleapis.com") {
      const form = opts.body;
      assert.equal(form.get("client_secret"), "client-secret");
      if (form.get("grant_type") === "authorization_code") {
        assert.equal(form.get("code"), "once");
        assert.equal(
          createHash("sha256")
            .update(form.get("code_verifier"))
            .digest("base64url"),
          f.challenge,
        );
        return json({
          access_token: "token-enroll",
          ...(f.noRefresh ? {} : { refresh_token: "renewable-0" }),
        });
      }
      assert.equal(form.get("grant_type"), "refresh_token");
      assert.equal(form.get("refresh_token"), "renewable-" + f.renewals);
      if (f.expired)
        return json(
          { error: "invalid_grant", error_description: "sensitive" },
          400,
        );
      f.renewals++;
      return json({
        access_token: "token-" + f.renewals,
        refresh_token: "renewable-" + f.renewals,
        expires_in: 3600,
      });
    }
    assert.equal(u.host, "firebasehosting.googleapis.com");
    assert.match(opts.headers.Authorization, /^Bearer token-/);
    if (f.unauthorized && opts.method === f.unauthorized) {
      f.unauthorized = null;
      return json({ error: { message: "sensitive" } }, 401);
    }
    if (u.pathname === "/v1beta1/projects/123/sites/report") {
      if (opts.method === "DELETE") {
        f.writes++;
        f.present = false;
        return json({});
      }
      return f.present ? json(site) : json({}, 404);
    }
    if (u.pathname.endsWith("/channels/live"))
      return json({ release: f.current });
    if (u.pathname.endsWith("/channels/live/releases"))
      return json({
        releases: [f.current, { type: "DEPLOY", version: { name: version } }],
      });
    assert.equal(opts.method, "POST");
    assert.equal(u.pathname, "/v1beta1/sites/report/releases");
    f.writes++;
    f.current = {
      name: release(f.writes + 1),
      ...JSON.parse(opts.body),
      ...(u.searchParams.has("versionName")
        ? {
            type: "DEPLOY",
            version: { name: u.searchParams.get("versionName") },
          }
        : {}),
    };
    return json(f.current);
  }
  // Every call reopens state, like a new native invocation after desktop exit.
  const run = (fn, own = owner) =>
    withGrants(dir, own, Hosting, fn, transport, () => f.time);
  f.control = (input) => run((g) => g.control(input));
  f.agent = (op, input = target, own) => run((g) => g.agent(op, input), own);
  f.begin = async (actions = ["inspect"]) => {
    const r = await f.control({
      action: "begin",
      owner,
      ...target,
      clientId,
      actions,
      redirect: "http://127.0.0.1:4999/",
    });
    f.challenge = r.challenge;
    return r;
  };
  f.complete = (state) =>
    f.control({ action: "complete", state, code: "once" });
  f.grant = async (actions) => f.complete((await f.begin(actions)).state);
  return f;
}

test("site grant survives restart, refreshes and rotates privately, and can be revoked offline", async (t) => {
  const f = fixture(t);
  const grant = await f.grant(["inspect", "offline", "restore"]);
  assert.equal(f.renewals, 0);
  assert.equal((await f.agent("inspect")).release, f.release(1));
  assert.equal(f.renewals, 1);
  f.unauthorized = "GET";
  assert.equal((await f.agent("inspect")).live, true);
  assert.equal(f.renewals, 2);
  assert.equal(
    (await f.agent("offline", { ...f.target, expectedRelease: f.release(1) }))
      .release,
    f.release(2),
  );
  const off = await f.agent("inspect");
  assert.equal(off.restorableVersion, f.version);
  await assert.rejects(
    f.agent("offline", { ...f.target, expectedRelease: f.release(1) }),
    /release changed/,
  );
  await assert.rejects(
    f.agent("restore", {
      ...f.target,
      expectedRelease: off.release,
      version: "different",
    }),
    /version changed/,
  );
  assert.equal(
    (
      await f.agent("restore", {
        ...f.target,
        expectedRelease: off.release,
        version: off.restorableVersion,
      })
    ).release,
    f.release(3),
  );
  const status = await f.control({ action: "status" });
  assert.equal(status.grants[0].lastOperation.action, "restore");
  assert.doesNotMatch(
    JSON.stringify([status, grant, off, await f.agent("list")]),
    /token-|renewable-|client-secret|verifier/,
  );
  if (process.platform !== "win32")
    assert.equal(
      statSync(join(f.dir, "agent-grants.sqlite")).mode & 0o777,
      0o600,
    );
  assert.match(
    readFileSync(join(f.dir, "agent-grants.sqlite"), "utf8"),
    /renewable-2/,
  );
  await assert.rejects(
    f.control({ action: "revoke", ...f.target, grantId: "stale" }),
    /grant changed/,
  );
  await f.control({ action: "revoke", ...f.target, grantId: grant.grantId });
  assert.deepEqual(await f.agent("list"), { grants: [] });
  assert.doesNotMatch(
    readFileSync(join(f.dir, "agent-grants.sqlite"), "utf8"),
    /renewable-|token-/,
  );
  await assert.rejects(f.agent("inspect"), /No active grant/);
});

test("permissions, live identity, owner and current release are checked before changes", async (t) => {
  const f = fixture(t);
  await f.grant();
  await assert.rejects(
    f.agent("offline", {
      ...f.target,
      action: "complete",
      expectedRelease: f.release(1),
    }),
    /No active grant/,
  );
  await assert.rejects(
    f.agent("control", { action: "begin", ...f.target }),
    /No active grant/,
  );
  assert.deepEqual(await f.agent("list", {}, "cluster-replacement"), {
    grants: [],
  });
  await assert.rejects(f.agent("inspect", f.target, "node-new"), /owner/);
  await f.grant(["inspect", "delete"]);
  const deletion = {
    ...f.target,
    expectedRelease: f.release(1),
    confirmSite: "report",
  };
  await assert.rejects(
    f.agent("delete", { ...deletion, confirmSite: "other" }),
    /exact site/,
  );
  await assert.rejects(
    f.agent("delete", { ...deletion, expectedRelease: "old" }),
    /release changed/,
  );
  f.site.labels["sinomo-resource"] = "replacement";
  await assert.rejects(f.agent("delete", deletion), /ownership changed/);
  assert.equal(f.writes, 0);
  f.site.labels["sinomo-resource"] = f.target.identity;
  f.site.type = "DEFAULT_SITE";
  await assert.rejects(f.grant(["inspect", "delete"]), /default Hosting/);
  await assert.rejects(f.agent("delete", deletion), /additional Firebase/);
  f.site.type = "USER_SITE";
  assert.equal((await f.agent("delete", deletion)).action, "delete");
  assert.equal(f.writes, 1);
  assert.deepEqual(await f.agent("list"), { grants: [] });
});

test("enrollment state expires, requires a renewable credential and is single-use", async (t) => {
  const f = fixture(t),
    first = await f.begin();
  await assert.rejects(f.complete("wrong"), /expired or was replaced/);
  f.time += 300001;
  await assert.rejects(f.complete(first.state), /expired or was replaced/);
  const second = await f.begin();
  f.noRefresh = true;
  await assert.rejects(f.complete(second.state), /offline access/);
  await assert.rejects(f.complete(second.state), /expired or was replaced/);
  assert.deepEqual(await f.agent("list"), { grants: [] });
});

test("401 on a write is never replayed and revoked Google credentials require reconnection", async (t) => {
  const f = fixture(t);
  await f.grant(["inspect", "offline"]);
  f.unauthorized = "POST";
  await assert.rejects(
    f.agent("offline", { ...f.target, expectedRelease: f.release(1) }),
    /HTTP 401/,
  );
  assert.equal(f.writes, 0);
  assert.equal(f.renewals, 1);
  f.expired = true;
  await assert.rejects(f.agent("inspect"), /expired or was revoked/);
  assert.equal(
    (await f.control({ action: "status" })).grants[0].needsReconnect,
    true,
  );
  await assert.rejects(f.agent("inspect"), /Reconnect the site grant/);
});

test(
  "a restarted host cannot race an in-flight worker, and worker death releases the grant transaction",
  { timeout: 10000 },
  async (t) => {
    const f = fixture(t),
      grant = await f.grant(["inspect"]);
    const revoke = { action: "revoke", ...f.target, grantId: grant.grantId };
    const workerScript = `
    import {withGrants} from ${JSON.stringify(new URL("../agent/grants.mjs", import.meta.url).href)};
    await withGrants(process.argv[1],"cluster-test",null, async grants=>{
      await grants.control(JSON.parse(process.argv[2]));
      process.send("transaction open");
      await new Promise(()=>setInterval(()=>{},1000));
    });`;
    const worker = spawn(
      process.execPath,
      [
        "--input-type=module",
        "-e",
        workerScript,
        f.dir,
        JSON.stringify(revoke),
      ],
      { stdio: ["ignore", "ignore", "inherit", "ipc"] },
    );
    t.after(() => worker.kill());
    const stopped = once(worker, "exit");
    assert.deepEqual((await once(worker, "message"))[0], "transaction open");
    await assert.rejects(f.control(revoke), /in progress/);
    worker.kill("SIGKILL");
    await stopped;
    assert.equal(
      (await f.control({ action: "status" })).grants[0].grantId,
      grant.grantId,
    );
    await f.control(revoke);
    await assert.rejects(f.agent("inspect"), /No active grant/);
  },
);
