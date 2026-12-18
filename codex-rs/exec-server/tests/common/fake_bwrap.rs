use std::path::Path;
use std::path::PathBuf;

pub(crate) fn write_fake_bwrap(bin_dir: &Path) -> anyhow::Result<PathBuf> {
    std::fs::create_dir_all(bin_dir)?;
    let fake_bwrap = bin_dir.join("bwrap");
    codex_utils_cargo_bin::write_executable(
        &fake_bwrap,
        r#"#!/bin/bash
set -euo pipefail

for arg in "$@"; do
  if [[ "${arg}" == "--help" ]]; then
    echo "Usage: bwrap --argv0 --perms --as-pid-1 --bind-fd --ro-bind-fd"
    exit 0
  fi
done

args=("$@")
argv0=""
drop_all=false
command_start=-1
for i in "${!args[@]}"; do
  if [[ "${args[$i]}" == "--bind-fd" || "${args[$i]}" == "--ro-bind-fd" ]]; then
    # The fixture runs in the host view, where the destination can still be a symlink.
    fd="${args[$((i + 1))]}"
    [[ "/proc/self/fd/$fd" -ef "${args[$((i + 2))]}" ]]
    exec {fd}<&-
  fi
  if [[ "${args[$i]}" == "--argv0" && $((i + 1)) -lt ${#args[@]} ]]; then
    argv0="${args[$((i + 1))]}"
  fi
  if [[ "${args[$i]}" == "--cap-drop" && "${args[i+1]:-}" == ALL ]]; then
    drop_all=true
  fi
  if [[ "${args[$i]}" == "--" ]]; then
    command_start=$((i + 1))
    break
  fi
done

if [[ "${command_start}" -lt 0 || "${command_start}" -ge "${#args[@]}" ]]; then
  echo "fake bwrap did not find an inner command" >&2
  exit 125
fi

cmd=("${args[@]:$command_start}")
case "${cmd[0]}" in
  /usr/bin/true|/bin/true|true)
    exec "${cmd[@]}"
    ;;
esac

printf '%s\n' "$*" >> "${0}.log"
if [[ -f "${0}.fail-once" ]]; then
  rm -f "${0}.fail-once"
  echo "forced fake bwrap failure" >&2
  exit 125
fi

# This fixture omits mounts, but the inner sandbox still checks that the
# launcher honored --cap-drop ALL. Only the child needs to lose privileges.
if [[ "$drop_all" == true && $(</proc/self/status) =~ (CapPrm|CapInh):[[:space:]]*0*[1-9a-fA-F] ]]; then
  launcher=(setpriv --no-new-privs --inh-caps=-all --ambient-caps=-all)
  if (( EUID == 0 )); then
    # Root regains capabilities on exec unless we clear the bounding set.
    # Without CAP_SETPCAP (bit 8), clear the process sets directly instead.
    # NoNewPrivs then prevents exec from restoring any permitted capabilities.
    if [[ $(</proc/self/status) =~ CapEff:[[:space:]]*([[:xdigit:]]+) ]] &&
        (( 16#${BASH_REMATCH[1]} & (1 << 8) )); then
      launcher+=(--bounding-set=-all)
    else
      exec capsh --no-new-privs --caps= --shell=/bin/bash -- -c 'exec -a "$0" "$@"' \
        "${argv0:-${cmd[0]}}" "${cmd[@]}"
    fi
  fi
  exec "${launcher[@]}" -- /bin/bash -c 'exec -a "$0" "$@"' \
    "${argv0:-${cmd[0]}}" "${cmd[@]}"
fi

if [[ -n "${argv0}" ]]; then
  exec -a "${argv0}" "${cmd[@]}"
fi
exec "${cmd[@]}"
"#,
    )?;
    Ok(fake_bwrap)
}
