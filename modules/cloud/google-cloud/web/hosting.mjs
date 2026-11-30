// Firebase Hosting publishes only the last, finalized version. A draft owns a copy
// of each selected file; preview and deploy always read from the same snapshot.
const hosting = "https://firebasehosting.googleapis.com/v1beta1";
const upload = "https://upload-firebasehosting.googleapis.com/upload";
const MAX_BYTES = 32 * 1024 * 1024;
const MAX_FILES = 256;
const idPattern = /^[a-z0-9](?:[a-z0-9-]{0,28}[a-z0-9])?$/;
const allowed =
  /\.(html?|css|js|mjs|json|txt|png|jpe?g|webp|gif|avif|svg|ico|woff2?|ttf|pdf|webmanifest)$/i;
const hex = (bytes) =>
  Array.from(new Uint8Array(bytes), (n) =>
    n.toString(16).padStart(2, "0"),
  ).join("");
const digest = async (bytes) =>
  hex(await crypto.subtle.digest("SHA-256", bytes));
export function validatePath(path) {
  if (
    typeof path !== "string" ||
    path.length > 512 ||
    !allowed.test(path) ||
    path
      .split("/")
      .some(
        (s) =>
          !/^[\p{L}\p{N}_-][\p{L}\p{N} ._-]*$/u.test(s) ||
          s.endsWith(".") ||
          s.endsWith(" "),
      ) ||
    /(?:^|\/)(?:firebase\.json|package(?:-lock)?\.json|node_modules|credentials\.json|desktop-oauth-client\.json|client_secret[^/]*\.json|[^/]*service.account[^/]*\.json)(?:\/|$)/i.test(
      path,
    )
  )
    throw new Error("Unsupported or private site path: " + path);
}
export async function snapshot(entries) {
  if (!entries.length || entries.length > MAX_FILES)
    throw new Error("Select between 1 and 256 static files.");
  const files = new Map();
  let size = 0;
  for (const { path, blob } of entries) {
    validatePath(path);
    if (files.has(path)) throw new Error("Duplicate file: " + path);
    size += blob.size;
    if (size > MAX_BYTES) throw new Error("A site can contain up to 32 MiB.");
    const bytes = await blob.arrayBuffer();
    const gz = await new Response(
      new Blob([bytes]).stream().pipeThrough(new CompressionStream("gzip")),
    ).blob();
    files.set(path, {
      raw: new Blob([bytes], { type: blob.type }),
      gz,
      hash: await digest(await gz.arrayBuffer()),
    });
  }
  if (!files.has("index.html"))
    throw new Error("Select a folder with index.html at its root.");
  const manifest = Object.fromEntries(
    [...files.keys()].sort().map((path) => ["/" + path, files.get(path).hash]),
  );
  return {
    files,
    manifest,
    size,
    revision: await digest(new TextEncoder().encode(JSON.stringify(manifest))),
  };
}
function id(value) {
  if (!idPattern.test(value))
    throw new Error("Invalid Google project or Hosting site ID.");
  return value;
}
export class Hosting {
  constructor(token, fetcher = globalThis.fetch.bind(globalThis)) {
    this.token = token;
    this.fetcher = fetcher;
  }
  async call(url, method = "GET", body, binary = false) {
    const response = await this.fetcher(url, {
      method,
      redirect: "error",
      credentials: "omit",
      headers: {
        Authorization: "Bearer " + this.token,
        ...(body === undefined
          ? {}
          : {
              "Content-Type": binary
                ? "application/octet-stream"
                : "application/json",
            }),
      },
      body:
        body === undefined ? undefined : binary ? body : JSON.stringify(body),
    });
    if (!response.ok) {
      const detail = await response.json().catch(() => ({}));
      const error = new Error(
        detail.error?.message || "Google returned HTTP " + response.status,
      );
      error.status = response.status;
      throw error;
    }
    if (binary) return;
    const text = await response.text();
    return text ? JSON.parse(text) : {};
  }
  async pages(url, field) {
    const values = [];
    let token;
    do {
      const next = new URL(url);
      if (token) next.searchParams.set("pageToken", token);
      const page = await this.call(next.href);
      values.push(...(page[field] || []));
      token = page.nextPageToken;
    } while (token);
    return values;
  }
  projects() {
    return this.pages(
      "https://firebase.googleapis.com/v1beta1/projects",
      "results",
    );
  }
  async sites(project) {
    const sites = await this.pages(
      hosting + "/projects/" + id(project) + "/sites",
      "sites",
    );
    return sites.filter(
      (site) => site.labels?.["sinomo-publisher"] === "sites-v1",
    );
  }
  async create(project, name) {
    return this.call(
      hosting + "/projects/" + id(project) + "/sites?siteId=" + id(name),
      "POST",
      { labels: { "sinomo-publisher": "sites-v1" } },
    );
  }
  async owned(project, name) {
    const site = await this.call(
      hosting + "/projects/" + id(project) + "/sites/" + id(name),
    );
    if (site.labels?.["sinomo-publisher"] !== "sites-v1")
      throw new Error("Choose a site created by Sinomo.");
  }
  async latest(name) {
    try {
      const channel = await this.call(
        hosting + "/sites/" + id(name) + "/channels/live",
      );
      return channel.release || null;
    } catch (error) {
      if (error.status === 404) return null;
      throw error;
    }
  }
  async release(name, url, payload, applied) {
    try {
      await this.call(url, "POST", payload);
    } catch (error) {
      if (error.status && error.status < 500) throw error;
      // Firebase may have accepted a release before the response was lost.
      try {
        if (applied(await this.latest(name))) return;
      } catch {}
      throw new Error(
        "Release outcome is unconfirmed. Refresh the project to check the live site before retrying.",
      );
    }
  }
  async publish(project, name, draft, expectedRelease) {
    await this.owned(project, name);
    const site = "sites/" + id(name);
    const message = "Sinomo revision " + draft.revision;
    const inspect = async () => {
      const latest = await this.latest(name);
      if (latest?.type !== "SITE_DISABLE" && latest?.message === message)
        return true;
      if ((latest?.name || null) !== expectedRelease)
        throw new Error(
          "The live release changed. Refresh and review it again.",
        );
      return false;
    };
    if (await inspect()) return;
    const version = await this.call(
      hosting + "/" + site + "/versions",
      "POST",
      { config: {} },
    );
    const prefix = site + "/versions/";
    if (
      !version.name?.startsWith(prefix) ||
      !/^[A-Za-z0-9_-]+$/.test(version.name.slice(prefix.length))
    )
      throw new Error("Unexpected Firebase version name.");
    const url = hosting + "/" + version.name;
    const result = await this.call(url + ":populateFiles", "POST", {
      files: draft.manifest,
    });
    const known = new Map(
      [...draft.files.values()].map((file) => [file.hash, file.gz]),
    );
    const target = upload + "/" + version.name + "/files";
    const required = result.uploadRequiredHashes || [];
    if (required.length && result.uploadUrl !== target)
      throw new Error("Unexpected Firebase upload destination.");
    for (const hash of new Set(required)) {
      if (!known.has(hash))
        throw new Error(
          "Firebase requested a file outside the reviewed draft.",
        );
      await this.call(target + "/" + hash, "POST", known.get(hash), true);
    }
    const finalized = await this.call(url + "?updateMask=status", "PATCH", {
      status: "FINALIZED",
    });
    if (finalized.status !== "FINALIZED" || finalized.name !== version.name)
      throw new Error("Firebase did not finalize the reviewed version.");
    if (await inspect()) return;
    await this.release(
      name,
      hosting +
        "/" +
        site +
        "/releases?versionName=" +
        encodeURIComponent(version.name),
      { message },
      (live) => live?.version?.name === version.name,
    );
  }
  async takeDown(project, name, expectedRelease) {
    await this.owned(project, name);
    const latest = await this.latest(name);
    if (!latest || latest.type === "SITE_DISABLE") return;
    if (latest.name !== expectedRelease)
      throw new Error("The live release changed. Refresh and review it again.");
    await this.release(
      name,
      hosting + "/sites/" + id(name) + "/releases",
      { type: "SITE_DISABLE", message: "Taken down in Sinomo" },
      (live) => live?.type === "SITE_DISABLE",
    );
  }
}
