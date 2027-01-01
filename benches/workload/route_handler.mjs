// Shared Week 6 benchmark workload ("route handler").
//
// The SAME module is executed by `sinter run` (JIT off / JIT on) and by
// Node.js 22 (and Bun when installed); only a tiny generated entry wrapper
// supplies the local HTTP server URLs, the runtime label and the iteration
// count. The workload does two things on every iteration:
//
//   1. JSON parse + schema validation of a deterministic request payload
//      (64 items: id / name / amount / tags / active);
//   2. one real async I/O round trip: `fetch()` to the local Python bench
//      server (`GET /io?round=N`), then JSON parse + schema validation of the
//      response payload (32 items).
//
// It uses only standard globals present in both runtimes (JSON, Date, fetch,
// Uint8Array-free plain strings). Per-iteration latencies and (under Node/Bun)
// `process.resourceUsage().maxRSS` are POSTed back to the bench server so the
// Python driver can compute p50/p99/p999 without parsing stdout.
//
// Deterministic payload shapes (the bench server mirrors these constants):
//   request  items: 64, amount_i = i * 3 + 1  -> sum = 6112
//   response items: 32, amount_i = i * 2 + 1  -> sum = 1024

export const REQUEST_ITEM_COUNT = 64;
export const RESPONSE_ITEM_COUNT = 32;
export const REQUEST_AMOUNT_SUM = 6112;
export const RESPONSE_AMOUNT_SUM = 1024;
export const DEFAULT_ITERATIONS = 40;

/** Builds the deterministic request payload; stringified once per process. */
export function buildRequestPayload() {
    const items = [];
    for (let i = 0; i < REQUEST_ITEM_COUNT; i++) {
        items.push({
            id: i,
            name: "item-" + i,
            amount: i * 3 + 1,
            tags: ["alpha", "beta", i % 2 === 0 ? "even" : "odd"],
            active: i % 3 !== 0,
        });
    }
    return { requestId: "bench-request-0001", items };
}

function validateRequestPayload(payload) {
    if (payload === null || typeof payload !== "object") {
        throw new Error("request payload is not an object");
    }
    if (payload.requestId !== "bench-request-0001") {
        throw new Error("unexpected requestId: " + payload.requestId);
    }
    const items = payload.items;
    if (!Array.isArray(items) || items.length !== REQUEST_ITEM_COUNT) {
        throw new Error("request items must have length " + REQUEST_ITEM_COUNT);
    }
    let sum = 0;
    for (let i = 0; i < items.length; i++) {
        const item = items[i];
        if (
            item === null ||
            typeof item !== "object" ||
            item.id !== i ||
            item.name !== "item-" + i ||
            !Number.isInteger(item.amount) ||
            item.amount !== i * 3 + 1 ||
            !Array.isArray(item.tags) ||
            item.tags.length !== 3 ||
            typeof item.tags[0] !== "string" ||
            typeof item.active !== "boolean"
        ) {
            throw new Error("invalid request item at " + i);
        }
        sum += item.amount;
    }
    if (sum !== REQUEST_AMOUNT_SUM) {
        throw new Error("request amount sum mismatch: " + sum);
    }
    return sum;
}

function validateResponsePayload(payload) {
    if (payload === null || typeof payload !== "object" || payload.ok !== true) {
        throw new Error("response payload missing ok=true");
    }
    const items = payload.items;
    if (!Array.isArray(items) || items.length !== RESPONSE_ITEM_COUNT) {
        throw new Error("response items must have length " + RESPONSE_ITEM_COUNT);
    }
    let sum = 0;
    for (let i = 0; i < items.length; i++) {
        const item = items[i];
        if (
            item === null ||
            typeof item !== "object" ||
            item.id !== i ||
            item.name !== "item-" + i ||
            item.amount !== i * 2 + 1 ||
            typeof item.unit !== "string"
        ) {
            throw new Error("invalid response item at " + i);
        }
        sum += item.amount;
    }
    if (sum !== RESPONSE_AMOUNT_SUM) {
        throw new Error("response amount sum mismatch: " + sum);
    }
    return sum;
}

function readSelfRssKb() {
    // Node and Bun expose `process.resourceUsage().maxRSS` (kB on Linux);
    // sinter has no `process` global and reports `rss_peak_kb` via --metrics.
    if (typeof process !== "undefined" && process && typeof process.resourceUsage === "function") {
        const usage = process.resourceUsage();
        if (usage && typeof usage.maxRSS === "number") {
            return usage.maxRSS;
        }
    }
    return null;
}

/**
 * Runs `iterations` rounds of JSON parse/validate + fetch I/O.
 *
 * @param {string} ioUrl       GET endpoint of the bench server (`/io`)
 * @param {string} reportUrl   POST endpoint receiving the timing report
 * @param {string} label       runtime label (e.g. `sinter-jit-off`)
 * @param {number} iterations  rounds to execute
 */
export async function runRoute(ioUrl, reportUrl, label, iterations = DEFAULT_ITERATIONS) {
    if (!Number.isInteger(iterations) || iterations < 1) {
        throw new Error("iterations must be a positive integer");
    }
    const requestText = JSON.stringify(buildRequestPayload());
    const latencies = [];
    let checksum = 0;
    let completed = 0;

    for (let round = 0; round < iterations; round++) {
        const started = Date.now();

        // 1. JSON parse + schema validation of the simulated request body.
        const requestPayload = JSON.parse(requestText);
        const requestSum = validateRequestPayload(requestPayload);

        // 2. Simulated async I/O: one real HTTP round trip to the local server.
        const response = await fetch(ioUrl + "?round=" + round);
        if (!response.ok) {
            throw new Error("io request failed: " + response.status);
        }
        const responsePayload = await response.json();
        const responseSum = validateResponsePayload(responsePayload);

        checksum = (checksum + requestSum + responseSum) % 2147483647;
        completed += 1;
        latencies.push(Date.now() - started);
    }

    const expected = (REQUEST_AMOUNT_SUM + RESPONSE_AMOUNT_SUM) * iterations;
    if (completed !== iterations || checksum !== expected) {
        throw new Error(
            "workload checksum mismatch: completed=" + completed + " checksum=" + checksum,
        );
    }

    const report = await fetch(
        reportUrl + "?label=" + encodeURIComponent(label),
        {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({
                label,
                iterations,
                completed,
                checksum,
                latencies,
                rss_kb: readSelfRssKb(),
            }),
        },
    );
    if (!report.ok) {
        throw new Error("report POST failed: " + report.status);
    }
    // Consume the small response body so no worker parks on an unread stream.
    await report.text();
    return checksum;
}
