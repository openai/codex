const { spawnSync } = require("node:child_process");
const dns = require("node:dns/promises");
const timers = require("node:timers/promises");

const MAC_WAIT_MS = 160_000;

// Match the HTTPS bypass rules in upload-artifact's @actions/http-client.
// Only probe when the uploader itself would resolve the host locally.
function usesLocalDns(url, env) {
  if (!env.https_proxy && !env.HTTPS_PROXY) return true;
  const host = url.hostname.toUpperCase();
  if (host === "LOCALHOST" || host.startsWith("127.") || host === "[::1]") {
    return true;
  }
  const hosts = [host, `${host}:${url.port || "443"}`];
  return (env.no_proxy || env.NO_PROXY || "").split(",").some((item) => {
    const rule = item.trim().toUpperCase();
    if (!rule) return false;
    if (rule === "*") return true;
    const suffix = rule.startsWith(".") ? rule : `.${rule}`;
    return hosts.some((name) => name === rule || name.endsWith(suffix));
  });
}

async function waitForArtifactDns(env) {
  // The runner supplies ACTIONS_RESULTS_URL to JavaScript actions. A proxy
  // can resolve it elsewhere, so a local lookup wouldn't tell us anything.
  const url = URL.parse(env.ACTIONS_RESULTS_URL ?? "");
  if (url?.protocol !== "https:" || !usesLocalDns(url, env)) return;

  // upload-artifact treats ENOTFOUND from CreateArtifact as terminal. Back
  // off before creating anything; the final lookup belongs to the uploader.
  // On macOS a brief negative answer can stay cached for about 75 seconds.
  // Even the lookup that triggers a refresh can return the stale answer.
  // Limit further probes by elapsed time within the three-minute step.
  const mac = env.RUNNER_OS === "macOS";
  const deadline = mac ? performance.now() + MAC_WAIT_MS : Infinity;
  const backoff = [5, 10, 20];
  while ((mac || backoff.length) && performance.now() < deadline) {
    try {
      await dns.lookup(url.hostname);
      return;
    } catch (error) {
      if (error.code !== "ENOTFOUND" && error.code !== "EAI_AGAIN") return;
      const seconds = backoff.shift() ?? 5;
      const delay = seconds + Math.floor(Math.random() * seconds);
      const ms = Math.min(
        delay * 1000,
        Math.ceil(deadline - performance.now()),
      );
      if (ms <= 0) return;
      console.log(`Artifact DNS ${error.code}; waiting ${ms / 1000}s.`);
      await timers.setTimeout(ms);
    }
  }
}

function main() {
  if (process.env.RUNNER_OS !== "macOS" || process.argv[2] === "--probe") {
    return waitForArtifactDns(process.env);
  }
  // dns.lookup() cannot cancel an in-flight system lookup. Run the Mac
  // probe in a child so this limit covers the lookup as well as the backoff.
  const result = spawnSync(process.execPath, [__filename, "--probe"], {
    stdio: "inherit",
    timeout: MAC_WAIT_MS,
    killSignal: "SIGKILL",
  });
  if (result.error?.code === "ETIMEDOUT") {
    console.log("Artifact DNS check timed out. Proceeding to the upload.");
    return;
  }
  if (result.error) throw result.error;
  process.exitCode = result.status ?? 1;
}

module.exports = { waitForArtifactDns };
if (require.main === module) main();
