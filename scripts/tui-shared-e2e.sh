#!/usr/bin/env bash
# End-to-end check of the shared TUI: one server process, several
# shells attaching to it, over real ptys (`script` allocates one, so the
# client's raw-mode path is exercised, not a shortcut).
#
# The needles are text that is *visible* on the final screen: the help
# output is longer than a pane, so the earlier lines scroll out of view.
set -uo pipefail

root=/mnt/nfs-repos/Prism
bin=$root/target/debug/prism
work=$(mktemp -d /tmp/opencode/prism-tui-XXXX)
cfg=$work/config
runs=$work/runs
ws=$work/ws
mkdir -p "$cfg" "$runs" "$ws/sub"
echo "hello from the workspace" > "$ws/notes.md"
echo "second file" > "$ws/sub/deep.txt"

export PRISM_CONFIG_DIR=$cfg
export PRISM_RUNS_DIR=$runs
# The socket and its record both live in the config root (no override:
# the default is what every host uses).
sock=$cfg/tui.sock
info=$cfg/tui.json

cat > "$cfg/settings.json" <<'JSON'
{
  "provider": "ollama",
  "model": "stub-model",
  "local_base_url": "http://127.0.0.1:9/v1"
}
JSON

fail() { echo "FAIL: $1"; exit 1; }

# A shell: raw mode in a pty of a usable size, this client attached to
# the shared server, and whatever it typed piped in.
#
# Two details the terminal demands and a pipe does not:
#   - the pty's inherited size is 0x0 on a headless box, so `stty -F
#     /dev/tty` gives it a real one before the client reads it;
#   - the client is in raw mode, where Enter is carriage return and every
#     key arrives as it is typed, so the keys are paced and "\n" in the
#     input text is sent as a carriage return.
shell() {
    local input=$1 out=$2
    local fifo=$work/$(basename "$out" .txt).fifo
    mkfifo "$fifo"
    {
        sleep 2
        # %b turns the "\n" in the caller's text into a real newline,
        # which the pacer then sends as the carriage return raw mode
        # reads as Enter.
        printf '%b' "$input" | python3 -c '
import sys, time
for ch in sys.stdin.read():
    if ch == "\n":
        sys.stdout.write("\r")
    else:
        sys.stdout.write(ch)
    sys.stdout.flush()
    time.sleep(0.12)
'
        # The writer keeps the fifo open a moment longer: a close reads
        # as an end-of-input byte, which raw mode delivers as a key.
        sleep 5
    } > "$fifo" &
    timeout 30 script -qec "stty -F /dev/tty cols 120 rows 40; $bin attach" /dev/null < "$fifo" > "$out" 2>&1
    rm -f "$fifo"
}

echo "== 1. the first shell starts the server and attaches =="
shell '/help\n' "$work/shell1.txt"
grep -q "plugins:" "$work/shell1.txt" || fail "shell 1 never rendered /help"
test -f "$info" || fail "the server wrote no record"
server_pid=$(python3 -c "import json;print(json.load(open('$info'))['pid'])")
echo "server pid: $server_pid"
kill -0 "$server_pid" 2>/dev/null || fail "the server died with the first shell"

echo "== 2. a second shell attaches to the same process =="
shell "/workspace $ws\n/tree\n" "$work/shell2.txt"
grep -q "notes.md" "$work/shell2.txt" || fail "shell 2 did not see the workspace tree"
still=$(python3 -c "import json;print(json.load(open('$info'))['pid'])")
test "$still" = "$server_pid" || fail "a second shell started a second server ($still vs $server_pid)"
kill -0 "$server_pid" 2>/dev/null || fail "the server died with the second shell"

echo "== 3. a third shell sees the state the others left =="
# The panels own the keyboard (like the MCP panel): a shell that lands in
# one presses Esc first, then its command is a command.
shell $'\x1b/runs\n' "$work/shell3.txt"
grep -q "runs" "$work/shell3.txt" || fail "shell 3 never rendered the run list"
third=$(python3 -c "import json;print(json.load(open('$info'))['pid'])")
test "$third" = "$server_pid" || fail "a third shell started another server"

echo "== 4. the server is stopped by name, and the socket goes with it =="
"$bin" tui --stop > "$work/stop.txt" || fail "stop failed"
cat "$work/stop.txt"
for _ in $(seq 1 40); do
    kill -0 "$server_pid" 2>/dev/null || break
    sleep 0.25
done
kill -0 "$server_pid" 2>/dev/null && fail "the server is still running after --stop"
test -f "$sock" && fail "the socket file was left behind"

echo "== 5. attaching with no server starts one =="
shell $'\x1b/workspace show\n' "$work/shell4.txt"
grep -q "workspace: $ws" "$work/shell4.txt" || fail "a fresh server did not remember the workspace"
new_pid=$(python3 -c "import json;print(json.load(open('$info'))['pid'])")
kill -0 "$new_pid" 2>/dev/null || fail "the fresh server is not running"
"$bin" tui --stop > /dev/null
for _ in $(seq 1 40); do
    kill -0 "$new_pid" 2>/dev/null || break
    sleep 0.25
done
kill -0 "$new_pid" 2>/dev/null && fail "the fresh server did not stop"
rm -rf "$work"
echo "TUI SHARED-SESSION E2E PASSED"