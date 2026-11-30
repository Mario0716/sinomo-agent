// Only the native module starts this worker with the host-supplied store path.
let input = "";
for await (const chunk of process.stdin) input += chunk;
try {
  const { dir, owner, operation, payload } = JSON.parse(input);
  const deadline = AbortSignal.timeout(30000);
  const result = await withGrants(
    dir,
    owner,
    Hosting,
    (delegated) =>
      operation === "control"
        ? delegated.control(payload)
        : delegated.agent(operation, payload),
    (url, opts) => fetch(url, { ...opts, signal: deadline }),
  );
  process.stdout.write(JSON.stringify({ result }));
} catch (e) {
  // System exceptions can contain request or filesystem details. Only surface
  // application errors and sanitized provider status messages.
  process.stdout.write(
    JSON.stringify({
      error:
        e.constructor === Error && !e.code
          ? e.message
          : "Agent connection failed. Check the module node and inspect the site before retrying a change.",
    }),
  );
}
