import test from "node:test";
import assert from "node:assert/strict";
import { gunzipSync } from "node:zlib";
import { createHash } from "node:crypto";
import { snapshot, publicationAttachment } from "../web/hosting.mjs";
const file = (path, text) => ({ path, blob: new Blob([text]) });
test("snapshot includes exact compressed bytes, stable revision and validated paths", async () => {
  const files = [
    file("index.html", "<img src='assets/test.png'>"),
    file("assets/test.png", "image"),
  ];
  const a = await snapshot(files),
    b = await snapshot(files.reverse());
  assert.equal(a.revision, b.revision);
  const attachment = Buffer.from(await publicationAttachment(a).arrayBuffer());
  const len = attachment.readUInt32BE(0);
  assert.equal(
    attachment.subarray(4, 4 + len).toString(),
    JSON.stringify(a.manifest),
  );
  let pos = 4 + len;
  for (const hash of Object.values(a.manifest).sort()) {
    const n = attachment.readUInt32BE(pos);
    pos += 4;
    assert.equal(
      createHash("sha256")
        .update(attachment.subarray(pos, pos + n))
        .digest("hex"),
      hash,
    );
    pos += n;
  }
  assert.equal(pos, attachment.length);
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
