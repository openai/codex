"""Run the real Linux helper and rotate a credential after the command starts."""

import fcntl
import os
from pathlib import Path
import subprocess
import sys

helper, home_name, profile = sys.argv[1:]
home = Path(home_name)
project = home / "project"
launch = [helper, "--sandbox-policy-cwd", project, "--permission-profile", profile]
descriptors = []
seals = fcntl.F_SEAL_WRITE | fcntl.F_SEAL_GROW | fcntl.F_SEAL_SHRINK | fcntl.F_SEAL_SEAL
(home / "alias").symlink_to("first")
(home / "neighbor").write_text("neighbor")
(home / "denied").write_text("denied")
for path in [home / "first", home / "second"]:
    path.write_text("original")
    source = os.open(path, os.O_PATH)
    writer = os.memfd_create("replacement", os.MFD_ALLOW_SEALING)
    os.write(writer, b"masked")
    fcntl.fcntl(writer, fcntl.F_ADD_SEALS, seals)
    masked = os.open(f"/proc/self/fd/{writer}", os.O_RDONLY)
    os.close(writer)
    descriptors.extend([source, masked])
    launch += ["--credential-file-source-fd", str(source)]
    launch += [
        "--credential-file-masked-fd",
        str(masked),
        "--credential-file-path",
        path,
    ]

carrier = os.memfd_create("command-env", os.MFD_ALLOW_SEALING)
os.write(carrier, b'{"PATH":"/usr/bin:/bin","LD_LIBRARY_PATH":"/command-only"}')
fcntl.fcntl(carrier, fcntl.F_ADD_SEALS, seals)
descriptors.append(carrier)
launch += ["--credential-file-command-env-fd", str(carrier)]
duplicate = fcntl.fcntl(descriptors[0], fcntl.F_DUPFD_CLOEXEC, 100)
descriptors.append(duplicate)
options = dict(
    cwd=project, pass_fds=descriptors, stdout=subprocess.PIPE, stderr=subprocess.PIPE
)
os.link(home / "first", project / "unsafe")
result = subprocess.run(
    launch + ["--", "touch", "ran"], stdin=subprocess.DEVNULL, **options
)
assert result.returncode and b"singly linked" in result.stderr, result.stderr
assert not (project / "ran").exists()
(project / "unsafe").unlink()

probe = """
set -eu
test "$(cat ../second)" = masked
test "$(cat ../neighbor)" = neighbor
test "$(cat nested/protected)" = original
if echo changed >> nested/protected; then exit 1; fi
echo writable > nested/result
if mv nested moved; then exit 1; fi
test ! -e "/proc/$$/fd/$1"
test ! -r "/proc/1/fd/$1"
test ! -e "/proc/$$/fd/$2"
test "$LD_LIBRARY_PATH" = /command-only
if cat ../denied || (echo changed >> ../first) || mv ../first ../away; then exit 1; fi
test "$(cat ../first)" = masked
echo ready
read -r release
test "$(cat ../alias)" = masked
echo done > result
"""
cmd = launch + ["--", "/bin/sh", "-ec", probe, "sh", str(duplicate), str(carrier)]
with subprocess.Popen(cmd, stdin=subprocess.PIPE, **options) as child:
    if child.stdout.readline() != b"ready\n":
        _, error = child.communicate()
        if child.returncode and (
            b"requires bubblewrap with native descriptor mounts" in error
            or b"Can't mount proc on /newroot/proc" in error
            or ("TEST_SRCDIR" in os.environ and b"alternate host mount" in error)
        ):
            print("Skipping credential projection", error, file=sys.stderr)
            sys.exit(77)
        raise RuntimeError(error)
    assert (home / "first").read_text() == "original"
    (home / "new").write_text("rotated")
    (home / "new").replace(home / "first")
    _, error = child.communicate(b"release\n", timeout=30)
    assert child.returncode == 0, error
assert (project / "result").read_text() == "done\n"
