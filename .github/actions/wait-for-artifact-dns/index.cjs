const dns = require("node:dns/promises");
const timers = require("node:timers/promises");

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
  for (const seconds of [5, 10, 20]) {
    try {
      await dns.lookup(url.hostname);
      return;
    } catch (error) {
      if (error.code !== "ENOTFOUND" && error.code !== "EAI_AGAIN") return;
      const delay = seconds + Math.floor(Math.random() * seconds);
      console.log(`Artifact DNS ${error.code}; waiting ${delay}s.`);
      await timers.setTimeout(delay * 1000);
    }
  }
}

module.exports = { waitForArtifactDns };
if (require.main === module) {
  waitForArtifactDns(process.env);
}
