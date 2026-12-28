import { expect, test } from "@playwright/test";
import { spawn, type ChildProcess } from "node:child_process";
import { randomBytes } from "node:crypto";
import { createServer, type Server } from "node:http";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { REMOTE } from "./support";

// Boots a second backend that exports to a fake OTLP receiver, like on Railway.
test.skip(REMOTE, "local-only tracing checks");

const RECEIVER_PORT = 4319;
const PORT = 8091;
const url = `http://localhost:${PORT}`;
const server = path.join(path.dirname(fileURLToPath(import.meta.url)), "..", "..", "server");

let receiver: Server;
let backend: ChildProcess;
const exports: { path?: string; header?: string | string[]; body: Buffer }[] = [];

test.beforeAll(async () => {
  receiver = createServer(async (req, res) => {
    const chunks: Buffer[] = [];
    for await (const chunk of req) chunks.push(chunk as Buffer);
    exports.push({ path: req.url, header: req.headers["x-test-key"], body: Buffer.concat(chunks) });
    res.writeHead(200, { "content-type": "application/x-protobuf" }).end();
  });
  await new Promise<void>((resolve) => receiver.listen(RECEIVER_PORT, resolve));
  backend = spawn(path.join(server, "target", process.env.E2E_PROFILE ?? "debug", "timeguessr"), {
    stdio: "ignore",
    env: {
      ...process.env,
      DATABASE_URL: process.env.E2E_DATABASE_URL ?? "postgres://postgres@localhost:5433/timeguessr_e2e",
      APP_URL: url,
      PORT: String(PORT),
      MAIL_DRIVER: "log",
      STATIC_DIR: path.join(server, "..", "web", "dist"),
      RUST_LOG: "warn", // must not affect the traces
      OTEL_EXPORTER_OTLP_ENDPOINT: `http://localhost:${RECEIVER_PORT}`,
      OTEL_EXPORTER_OTLP_PROTOCOL: "http/protobuf",
      OTEL_EXPORTER_OTLP_HEADERS: "x-test-key=secret",
      OTEL_SERVICE_NAME: "web",
      OTEL_SERVICE_VERSION: "abc123",
      OTEL_BSP_SCHEDULE_DELAY: "200",
    },
  });
  await expect
    .poll(() => fetch(`${url}/api/health`).then((r) => r.status, () => 0), { timeout: 30_000 })
    .toBe(200);
});

test.afterAll(async () => {
  backend?.kill();
  receiver?.close();
});

/** Fields of a protobuf message: number -> values (length-delimited ones as buffers). */
function decode(buf: Buffer): Record<number, (Buffer | number)[]> {
  const out: Record<number, (Buffer | number)[]> = {};
  let i = 0;
  const varint = () => {
    let value = 0;
    for (let scale = 1; ; scale *= 128) {
      const byte = buf[i++];
      value += (byte & 127) * scale;
      if (byte < 128) return value;
    }
  };
  while (i < buf.length) {
    const tag = varint();
    const size = { 0: 0, 1: 8, 2: -1, 5: 4 }[tag & 7]!;
    const length = size < 0 ? varint() : size;
    (out[tag >> 3] ??= []).push(length || size < 0 ? buf.subarray(i, (i += length)) : varint());
  }
  return out;
}

function attributes(list: (Buffer | number)[] = []): Record<string, string | number> {
  return Object.fromEntries(
    list.map((kv) => {
      const { 1: key, 2: any } = decode(kv as Buffer);
      const value = Object.values(decode(any[0] as Buffer))[0][0];
      return [String(key[0]), typeof value === "number" ? value : value.toString()];
    }),
  );
}

/** Exported spans of a trace (opentelemetry/proto/trace/v1/trace.proto). */
function spansOf(traceId: string) {
  const nested = (messages: Buffer[], field: number) =>
    messages.flatMap((m) => (decode(m)[field] ?? []) as Buffer[]);
  return nested(nested(exports.map((e) => e.body), 1), 2)
    .flatMap((scope) => (decode(scope)[2] ?? []) as Buffer[])
    .map((span) => decode(span))
    .filter((span) => (span[1][0] as Buffer).toString("hex") === traceId)
    .map((span) => ({
      id: (span[2][0] as Buffer).toString("hex"),
      parent: (span[4]?.[0] as Buffer | undefined)?.toString("hex"),
      name: String(span[5][0]),
      kind: span[6][0],
      attributes: attributes(span[9]),
    }));
}

const SERVER = 2;
const CLIENT = 3;

test("requests continue the edge's trace and their queries are client spans", async () => {
  const traceId = randomBytes(16).toString("hex");
  const edgeSpan = randomBytes(8).toString("hex");
  const token = `secret-${randomBytes(8).toString("hex")}`;
  const res = await fetch(`${url}/api/collect/${token}`, {
    headers: { traceparent: `00-${traceId}-${edgeSpan}-01` },
  });
  expect(res.status).toBe(404);

  await expect.poll(() => spansOf(traceId).length, { timeout: 10_000 }).toBe(2);
  const request = spansOf(traceId).find((s) => s.kind === SERVER)!;
  expect(request).toMatchObject({
    parent: edgeSpan,
    name: "GET /api/collect/{token}",
    attributes: { "http.request.method": "GET", "http.route": "/api/collect/{token}", "http.response.status_code": 404 },
  });
  const query = spansOf(traceId).find((s) => s.kind === CLIENT)!;
  expect(query).toMatchObject({
    parent: request.id,
    name: "SELECT participant_progress",
    attributes: { "db.system.name": "postgresql", "db.operation.name": "SELECT", "db.response.returned_rows": 0 },
  });
  expect(query.attributes["db.namespace"]).toBeTruthy();
  expect(query.attributes["db.query.text"]).toContain("WHERE token = $1");

  expect(exports.every((e) => e.path === "/v1/traces" && e.header === "secret")).toBe(true);
  const sent = Buffer.concat(exports.map((e) => e.body)).toString("latin1");
  expect(sent).toContain("abc123"); // service.version
  expect(sent, "tokens in URLs must stay out of the traces").not.toContain(token);
});

test("a request the edge did not sample exports nothing", async () => {
  const traceId = randomBytes(16).toString("hex");
  await fetch(`${url}/api/health`, {
    headers: { traceparent: `00-${traceId}-${randomBytes(8).toString("hex")}-00` },
  });
  await new Promise((resolve) => setTimeout(resolve, 1000));
  expect(spansOf(traceId)).toEqual([]);
});
