// Browser acceptance uses the compiled Rust module with local, test-only Google endpoints.
import http from "node:http";
import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import { once } from "node:events";
export async function nativeFixture(owner, google) {
  const server = http.createServer(async (req, res) => {
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const base = "http://127.0.0.1:" + server.address().port;
    try {
      await google(
        new URL(req.url, base),
        req.method,
        req.headers,
        Buffer.concat(chunks),
        (value, status = 200) => {
          res.writeHead(status, { "Content-Type": "application/json" });
          res.end(Buffer.isBuffer(value) ? value : JSON.stringify(value));
        },
      );
    } catch (e) {
      res.writeHead(500);
      res.end();
      console.error(e);
    }
  });
  await new Promise((ok) => server.listen(0, "127.0.0.1", ok));
  const child = spawn(
    "cargo",
    [
      "test",
      "--locked",
      "-p",
      "sinomo-google-cloud",
      "--lib",
      "native_tests::browser_fixture",
      "--",
      "--ignored",
      "--exact",
      "--nocapture",
    ],
    {
      stdio: ["pipe", "pipe", "inherit"],
      env: {
        ...process.env,
        SINOMO_TEST_FIREBASE: "http://127.0.0.1:" + server.address().port,
        SINOMO_TEST_CLOUD_OWNER: owner,
      },
    },
  );
  let id = 0;
  const pending = new Map();
  createInterface({ input: child.stdout }).on("line", (line) => {
    const at = line.indexOf("CLOUD_FIXTURE ");
    if (at === -1) return;
    const { id, result } = JSON.parse(line.slice(at + 14));
    pending.get(id)?.(result);
    pending.delete(id);
  });
  const stopped = once(child, "exit").then(([code]) => {
    for (const resolve of pending.values())
      resolve({ error: "Rust fixture exited: " + code });
    pending.clear();
    return code;
  });
  function invoke(operation, input, attachment) {
    if (child.exitCode !== null)
      throw new Error("Rust fixture is unavailable.");
    const key = ++id;
    return new Promise((resolve) => {
      pending.set(key, resolve);
      child.stdin.write(
        JSON.stringify({
          id: key,
          operation,
          input,
          attachment: attachment?.toString("base64"),
        }) + "\n",
      );
    });
  }
  const ready = await invoke("list", {});
  if (ready.error) {
    server.close();
    throw new Error(ready.error);
  }
  return {
    async relay(req, res) {
      const chunks = [];
      for await (const chunk of req) chunks.push(chunk);
      const data = Buffer.concat(chunks);
      const upload = req.url.endsWith("/upload");
      const split = upload ? 4 + data.readUInt32BE(0) : data.length;
      const input = JSON.parse(data.subarray(upload ? 4 : 0, split));
      const result = await invoke(
        "control",
        input,
        upload ? data.subarray(split) : undefined,
      );
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(JSON.stringify(result));
    },
    async agent(op, input) {
      const result = await invoke(op, input);
      if (result.error) throw new Error(result.error);
      return result;
    },
    async close() {
      child.stdin.end();
      await stopped;
      server.close();
    },
  };
}
