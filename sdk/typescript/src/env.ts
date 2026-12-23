/** Match spawn's lookup for an uppercase environment variable name. */
export function envKey(
  env: NodeJS.ProcessEnv,
  name: string,
  platform: NodeJS.Platform = process.platform,
): string {
  if (platform !== "win32") return name;
  // Node passes only the lexicographically first spelling of a Windows variable.
  return (
    Object.keys(env)
      .filter((key) => key.toUpperCase() === name)
      .sort()[0] ?? name
  );
}
