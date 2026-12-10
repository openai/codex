const assert = require("node:assert/strict");
const dns = require("node:dns/promises");
const { test } = require("node:test");
const timers = require("node:timers/promises");
const { waitForArtifactDns } = require("./index.cjs");

const env = { ACTIONS_RESULTS_URL: "https://results.invalid:443/private" };

function stub(t, errors) {
  const hosts = [];
  const delays = [];
  t.mock.method(dns, "lookup", async (host) => {
    hosts.push(host);
    if (errors.length) {
      throw Object.assign(new Error(), { code: errors.shift() });
    }
  });
  t.mock.method(timers, "setTimeout", async (ms) => delays.push(ms));
  t.mock.method(Math, "random", () => 0.5);
  return { hosts, delays };
}

test("no wait on success, no probe for missing or proxied endpoints", async (t) => {
  const { hosts, delays } = stub(t, []);
  await waitForArtifactDns({});
  await waitForArtifactDns({ ...env, HTTPS_PROXY: "http://proxy.invalid" });
  await waitForArtifactDns(env);
  assert.deepEqual(hosts, ["results.invalid"]);
  assert.deepEqual(delays, []);
});

test("probe and back off if the uploader bypasses the HTTPS proxy", async (t) => {
  const { hosts, delays } = stub(t, ["ENOTFOUND"]);
  const proxied = { ...env, HTTPS_PROXY: "http://proxy.invalid" };
  await waitForArtifactDns({
    ...proxied,
    NO_PROXY: "other.invalid, RESULTS.INVALID:443",
  });
  assert.deepEqual(hosts, ["results.invalid", "results.invalid"]);
  assert.deepEqual(delays, [7000]);
});

test("respect port, domain boundaries and lowercase no_proxy precedence", async (t) => {
  const { hosts } = stub(t, []);
  for (const [no_proxy, direct] of [
    ["results.invalid:444", false],
    ["sults.invalid", false],
    [".results.invalid", false],
    [".invalid", true],
    ["invalid:443", true],
    ["*", true],
  ]) {
    const before = hosts.length;
    await waitForArtifactDns({
      ...env,
      https_proxy: "http://proxy.invalid",
      NO_PROXY: "*",
      no_proxy,
    });
    assert.equal(hosts.length - before, direct ? 1 : 0, no_proxy);
  }
});

test("back off only on lookup failures and stop as soon as DNS recovers", async (t) => {
  const { hosts, delays } = stub(t, ["ENOTFOUND", "EAI_AGAIN"]);
  await waitForArtifactDns(env);
  assert.equal(hosts.length, 3);
  assert.deepEqual(delays, [7000, 15000]);
});

test("persistent failure leaves the decision to the normal upload", async (t) => {
  const { hosts, delays } = stub(t, Array(5).fill("ENOTFOUND"));
  await waitForArtifactDns(env);
  assert.equal(hosts.length, 3);
  assert.deepEqual(delays, [7000, 15000, 30000]);
});

test("unrelated errors do not delay uploads", async (t) => {
  const { delays } = stub(t, ["EINVAL"]);
  await waitForArtifactDns(env);
  assert.deepEqual(delays, []);
});
