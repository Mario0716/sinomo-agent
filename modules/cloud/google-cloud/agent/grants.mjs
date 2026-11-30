// Embedded alongside the same Hosting client used by the desktop. No script or
// endpoint comes from RPC input. The worker holds the transaction until it exits.
import { randomBytes, createHash, timingSafeEqual } from "node:crypto";
import { readFileSync, openSync, closeSync } from "node:fs";
import { DatabaseSync } from "node:sqlite";
import { join } from "node:path";

const operations = ["inspect", "offline", "restore", "delete"];
const secret = () => randomBytes(32).toString("base64url");
const oauth = "https://oauth2.googleapis.com/token";
const requireValue = (ok, detail) => {
  if (!ok) throw new Error(detail);
};
const sameSecret = (a, b) =>
  typeof a === "string" &&
  typeof b === "string" &&
  Buffer.byteLength(a) === Buffer.byteLength(b) &&
  timingSafeEqual(Buffer.from(a), Buffer.from(b));

class GrantStore {
  constructor(dir, db) {
    this.dir = dir;
    this.db = db;
  }
  load() {
    const row = this.db.prepare("SELECT state FROM grants WHERE id=1").get();
    return row
      ? JSON.parse(row.state)
      : { schema: 1, grants: {}, pending: null };
  }
  client() {
    try {
      return JSON.parse(
        readFileSync(join(this.dir, "desktop-oauth-client.json"), "utf8"),
      ).installed;
    } catch {
      throw new Error("Configure the desktop OAuth client on the module node.");
    }
  }
  save(state) {
    this.db
      .prepare(
        "INSERT INTO grants (id,state) VALUES (1,?) ON CONFLICT(id) DO UPDATE SET state=excluded.state",
      )
      .run(JSON.stringify(state));
  }
}

// Hold the write transaction in the process that actually contacts Google.
// A restarted daemon cannot revoke and then be overwritten by an older worker.
export async function withGrants(
  dir,
  owner,
  HostingClient,
  run,
  transport,
  now,
) {
  const path = join(dir, "agent-grants.sqlite");
  closeSync(openSync(path, "a", 0o600));
  const db = new DatabaseSync(path);
  try {
    try {
      db.exec("PRAGMA secure_delete=ON; BEGIN IMMEDIATE");
    } catch (e) {
      if (e.errcode === 5)
        throw new Error(
          "Another agent grant operation is in progress. Retry shortly.",
        );
      throw e;
    }
    db.exec(
      "CREATE TABLE IF NOT EXISTS grants (id INTEGER PRIMARY KEY CHECK(id=1), state TEXT NOT NULL)",
    );
    const grants = new Delegations(
      new GrantStore(dir, db),
      owner,
      HostingClient,
      transport,
      now,
    );
    // Persist accepted refresh-token rotation and invalidation even when a
    // subsequent Firebase operation fails. Process death rolls back the call.
    try {
      return await run(grants);
    } finally {
      db.exec("COMMIT");
    }
  } finally {
    db.close();
  }
}

class Delegations {
  constructor(
    store,
    owner,
    HostingClient,
    transport = globalThis.fetch.bind(globalThis),
    now = Date.now,
  ) {
    this.store = store;
    this.owner = owner;
    this.HostingClient = HostingClient;
    this.transport = transport;
    this.now = now;
    this.state = store.load();
    requireValue(
      this.state.schema === 1 && this.state.grants,
      "Unknown agent grant store format.",
    );
  }
  save() {
    this.store.save(this.state);
  }
  key(project, site) {
    requireValue(
      typeof project === "string" && /^[0-9]{1,30}$/.test(project),
      "Expected a Firebase project number.",
    );
    requireValue(
      typeof site === "string" &&
        /^[a-z0-9](?:[a-z0-9-]{0,28}[a-z0-9])?$/.test(site),
      "Invalid Firebase Hosting site ID.",
    );
    return project + "/" + site;
  }
  binding(owner) {
    requireValue(
      typeof owner === "string" && owner === this.owner,
      "The site's Sinomo owner does not match this node's cluster.",
    );
  }
  client() {
    const client = this.store.client();
    requireValue(
      client &&
        typeof client.client_id === "string" &&
        client.client_id.endsWith(".apps.googleusercontent.com"),
      "Configure the desktop OAuth client on the module node.",
    );
    return client;
  }
  summary(g) {
    return {
      project: g.project,
      site: g.site,
      identity: g.identity,
      grantId: g.grantId,
      owner: g.owner,
      actions: g.actions,
      authorizedAt: g.authorizedAt,
      needsReconnect: !!g.needsReconnect,
      lastOperation: g.lastOperation || null,
    };
  }
  async token(form) {
    const r = await this.transport(oauth, {
      method: "POST",
      redirect: "error",
      body: new URLSearchParams(form),
    });
    if (!r.ok) {
      const body = await r.json().catch(() => ({}));
      const error = new Error(
        body.error === "invalid_grant"
          ? "Google authorization expired or was revoked; reconnect this grant."
          : "Google token request failed (HTTP " + r.status + ").",
      );
      error.invalidGrant = body.error === "invalid_grant";
      throw error;
    }
    const data = await r.json();
    requireValue(
      typeof data.access_token === "string" && data.access_token.length > 0,
      "Google did not issue an access token.",
    );
    if (data.scope !== undefined)
      requireValue(
        typeof data.scope === "string" &&
          data.scope
            .split(" ")
            .includes("https://www.googleapis.com/auth/firebase"),
        "Google did not authorize Firebase access.",
      );
    return data;
  }
  clientForm(client) {
    return {
      client_id: client.client_id,
      ...(client.client_secret ? { client_secret: client.client_secret } : {}),
    };
  }
  // Sanitize provider errors before returning them across an agent or UI boundary.
  async google(url, opts) {
    const r = await this.transport(url, opts);
    if (!r.ok) return new Response("", { status: r.status });
    return r;
  }
  async control(input) {
    if (input.action === "status")
      return {
        grants: Object.values(this.state.grants).map((g) => this.summary(g)),
      };
    if (input.action === "complete") return this.complete(input);
    const key = this.key(input.project, input.site);
    if (input.action === "revoke") {
      const existing = this.state.grants[key];
      if (!existing) return { revoked: true };
      requireValue(
        input.grantId === existing.grantId,
        "The grant changed; refresh before revoking.",
      );
      delete this.state.grants[key];
      if (this.state.pending?.key === key) this.state.pending = null;
      this.save();
      return { revoked: true };
    }
    requireValue(input.action === "begin", "Unknown grant control.");
    this.binding(input.owner);
    requireValue(
      typeof input.identity === "string" &&
        /^[a-zA-Z0-9-]{1,64}$/.test(input.identity),
      "Refresh the site identity before authorizing.",
    );
    requireValue(
      Array.isArray(input.actions) &&
        input.actions.includes("inspect") &&
        input.actions.every((a) => operations.includes(a)),
      "Invalid agent permissions.",
    );
    const redirect = new URL(input.redirect);
    requireValue(
      redirect.protocol === "http:" &&
        redirect.hostname === "127.0.0.1" &&
        redirect.port &&
        redirect.href === redirect.origin + "/",
      "Expected a local desktop redirect.",
    );
    const client = this.client();
    requireValue(
      client.client_id === input.clientId,
      "Desktop and module node must use the same configured OAuth application.",
    );
    requireValue(
      this.state.grants[key] || Object.keys(this.state.grants).length < 32,
      "This node has reached its site grant limit.",
    );
    const p = {
      key,
      project: input.project,
      site: input.site,
      owner: input.owner,
      identity: input.identity,
      actions: [...new Set(input.actions)],
      redirect: redirect.href,
      clientId: client.client_id,
      verifier: secret(),
      state: secret(),
      expires: this.now() + 300000,
    };
    this.state.pending = p;
    this.save();
    return {
      state: p.state,
      challenge: createHash("sha256").update(p.verifier).digest("base64url"),
      clientId: p.clientId,
    };
  }
  async complete(input) {
    const p = this.state.pending;
    requireValue(
      p && sameSecret(input.state, p.state) && p.expires > this.now(),
      "Agent authorization expired or was replaced.",
    );
    requireValue(
      typeof input.code === "string" &&
        input.code.length > 0 &&
        input.code.length <= 4096,
      "Invalid authorization code.",
    );
    this.binding(p.owner);
    const client = this.client();
    requireValue(
      client.client_id === p.clientId,
      "OAuth application changed during authorization.",
    );
    this.state.pending = null;
    this.save(); // single-use code, including on ambiguous exchange
    const data = await this.token({
      ...this.clientForm(client),
      grant_type: "authorization_code",
      code: input.code,
      code_verifier: p.verifier,
      redirect_uri: p.redirect,
    });
    requireValue(
      typeof data.refresh_token === "string" && data.refresh_token.length > 0,
      "Google did not issue offline access; authorize again.",
    );
    const api = new this.HostingClient(
      data.access_token,
      this.google.bind(this),
      p.owner,
    );
    const site = await api.owned(p.project, p.site, p.identity);
    requireValue(
      !p.actions.includes("delete") || site.type === "USER_SITE",
      "The default Hosting site cannot be deleted.",
    );
    const grant = {
      grantId: secret(),
      project: p.project,
      site: p.site,
      identity: p.identity,
      owner: p.owner,
      actions: p.actions,
      clientId: p.clientId,
      refresh: data.refresh_token,
      authorizedAt: new Date(this.now()).toISOString(),
    };
    this.state.grants[p.key] = grant;
    this.save();
    return this.summary(grant);
  }
  async access(g, force = false) {
    if (!force && g.access && g.expires > this.now() + 60000) return g.access;
    const client = this.client();
    requireValue(
      g.clientId === client.client_id,
      "The OAuth application changed; reconnect this site grant.",
    );
    try {
      const data = await this.token({
        ...this.clientForm(client),
        grant_type: "refresh_token",
        refresh_token: g.refresh,
      });
      g.refresh = data.refresh_token || g.refresh;
      g.access = data.access_token;
      g.expires = this.now() + Math.max(0, Number(data.expires_in) || 0) * 1000;
      g.needsReconnect = false;
      this.save();
      return g.access;
    } catch (e) {
      if (e.invalidGrant) {
        g.needsReconnect = true;
        delete g.access;
        this.save();
      }
      throw e;
    }
  }
  async agent(action, input) {
    if (action === "list")
      return {
        grants: Object.values(this.state.grants)
          .filter((g) => g.owner === this.owner)
          .map((g) => this.summary(g)),
      };
    const key = this.key(input.project, input.site),
      g = this.state.grants[key];
    requireValue(
      g && g.actions.includes(action),
      "No active grant for this site and operation.",
    );
    this.binding(g.owner);
    requireValue(
      input.identity === g.identity,
      "Site grant identity mismatch.",
    );
    requireValue(
      !g.needsReconnect,
      "Reconnect the site grant before running agent operations.",
    );
    if (action !== "inspect") {
      requireValue(
        Object.hasOwn(input, "expectedRelease") &&
          (input.expectedRelease === null ||
            (typeof input.expectedRelease === "string" &&
              input.expectedRelease.length <= 512)),
        "Inspect the current release first.",
      );
      if (action === "delete")
        requireValue(
          input.confirmSite === g.site,
          "Deletion requires the exact site ID in confirmSite.",
        );
    }
    let token = await this.access(g),
      refreshed = false;
    const api = new this.HostingClient(
      token,
      async (url, opts) => {
        const send = () =>
          this.google(url, {
            ...opts,
            headers: { ...opts.headers, Authorization: "Bearer " + token },
          });
        let response = await send();
        if (response.status === 401) {
          delete g.access;
          this.save();
          if (opts.method === "GET" && !refreshed) {
            refreshed = true;
            token = await this.access(g, true);
            response = await send();
          }
        }
        return response;
      },
      g.owner,
    );
    if (action === "inspect") {
      await api.owned(g.project, g.site, g.identity);
      const release = await api.latest(g.site);
      const previous =
        release?.type === "SITE_DISABLE" && g.actions.includes("restore")
          ? await api.previousVersion(g.site).catch((e) => {
              if (
                e.message !==
                "No previous live version is available to restore."
              )
                throw e;
              return null;
            })
          : null;
      return {
        ...this.summary(g),
        live: !!release && release.type !== "SITE_DISABLE",
        release: release?.name || null,
        restorableVersion: previous?.version?.name || null,
      };
    }
    if (action === "offline")
      await api.takeDown(g.project, g.site, input.expectedRelease, g.identity);
    else if (action === "restore")
      await api.restore(
        g.project,
        g.site,
        g.identity,
        input.expectedRelease,
        input.version,
      );
    else if (action === "delete") {
      await api.remove(g.project, g.site, g.identity, input.expectedRelease);
      delete this.state.grants[key];
    } else throw new Error("Unknown unattended operation.");
    let release = null;
    if (action !== "delete") {
      const actual = await api.latest(g.site);
      requireValue(
        action === "offline"
          ? !actual || actual.type === "SITE_DISABLE"
          : actual?.version?.name === input.version &&
              actual.type !== "SITE_DISABLE",
        "The operation outcome is unconfirmed. Inspect the site before retrying.",
      );
      release = actual?.name || null;
    }
    const receipt = {
      release,
      action,
      project: g.project,
      site: g.site,
      identity: g.identity,
      priorRelease: input.expectedRelease,
      completedAt: new Date(this.now()).toISOString(),
    };
    g.lastOperation = receipt;
    this.save();
    return receipt;
  }
}
