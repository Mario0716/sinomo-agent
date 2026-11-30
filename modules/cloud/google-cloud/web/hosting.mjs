// Firebase Hosting publishes only the last, finalized version. A draft owns a copy
// of each selected file; preview and deploy always read from the same snapshot.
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
  if (typeof value !== "string" || !idPattern.test(value))
    throw new Error("Invalid Google project or Hosting site ID.");
  return value;
}
// The document carries only the temporary manual token. The Rust module owns
// Google requests, resource checks and release reconciliation.
async function documentControl(input, attachment) {
  const metadata = JSON.stringify(input);
  let body = metadata,
    path = "./control",
    type = "application/json";
  if (attachment) {
    const header = new TextEncoder().encode(metadata);
    body = new Blob([lengthPrefix(header.byteLength), header, attachment]);
    path = "./upload";
    type = "application/octet-stream";
  }
  const response = await fetch(path, {
    method: "POST",
    headers: { "Content-Type": type },
    credentials: "omit",
    cache: "no-store",
    body,
  });
  const result = await response
    .json()
    .catch(() => ({ error: "Cannot contact the Google Cloud module." }));
  if (!response.ok || result.error) {
    const error = new Error(result.error || "Document control failed.");
    error.status = result.status || response.status;
    throw error;
  }
  return result;
}
function lengthPrefix(length) {
  const bytes = new Uint8Array(4);
  new DataView(bytes.buffer).setUint32(0, length);
  return bytes;
}
export function publicationAttachment(draft) {
  const manifest = new TextEncoder().encode(JSON.stringify(draft.manifest));
  const parts = [lengthPrefix(manifest.byteLength), manifest];
  const files = new Map([...draft.files.values()].map((f) => [f.hash, f.gz]));
  for (const hash of [...files.keys()].sort()) {
    const file = files.get(hash);
    parts.push(lengthPrefix(file.size), file);
  }
  return new Blob(parts);
}
export class Hosting {
  constructor(token, owner) {
    this.owner = owner;
    this.token = token;
    this.identities = new Map();
  }
  static async signIn(client, code, verifier, redirect, owner) {
    const { value } = await documentControl({
      action: "hosting",
      operation: "signIn",
      client: {
        client_id: client.client_id,
        client_secret: client.client_secret,
      },
      code,
      verifier,
      redirect,
    });
    return new Hosting(value.access_token, owner);
  }
  async run(operation, input = {}, attachment) {
    const { value } = await documentControl(
      {
        action: "hosting",
        operation,
        token: this.token,
        owner: this.owner,
        ...input,
      },
      attachment,
    );
    return value;
  }
  async pages(operation, project) {
    let cursor = null;
    const seen = new Set(),
      rows = [];
    do {
      const page = await this.run(operation, { project, cursor });
      rows.push(...page.rows);
      cursor = page.next;
      if (cursor && seen.has(cursor))
        throw new Error("Invalid inventory cursor.");
      seen.add(cursor);
    } while (cursor);
    return rows;
  }
  projects() {
    return this.pages("projects");
  }
  async sites(project) {
    const rows = await this.pages("sites", project);
    for (const row of rows)
      this.identities.set(row.name, row.labels["sinomo-resource"]);
    return rows;
  }
  target(project, site, identity) {
    return {
      project,
      site,
      identity:
        identity ||
        this.identities.get("projects/" + project + "/sites/" + site),
    };
  }
  latest(project, site) {
    return this.run("latest", { project, site });
  }
  previousVersion(project, site, identity) {
    return this.run("previous", this.target(project, site, identity));
  }
  async create(project, site) {
    const row = await this.run("create", { project, site });
    this.identities.set(row.name, row.labels["sinomo-resource"]);
    return row;
  }
  publish(project, site, draft, expectedRelease) {
    return this.run(
      "publish",
      {
        ...this.target(project, site),
        revision: draft.revision,
        expectedRelease,
      },
      publicationAttachment(draft),
    );
  }
  takeDown(project, site, expectedRelease, identity) {
    return this.run("offline", {
      ...this.target(project, site, identity),
      expectedRelease,
    });
  }
  restore(project, site, identity, expectedRelease, version) {
    return this.run("restore", {
      ...this.target(project, site, identity),
      expectedRelease,
      version,
    });
  }
  remove(project, site, identity, expectedRelease, confirmSite) {
    return this.run("delete", {
      ...this.target(project, site, identity),
      expectedRelease,
      confirmSite,
    });
  }
  adopt(project, site, expectedRelease) {
    return this.run("adopt", { project, site, expectedRelease });
  }
}
