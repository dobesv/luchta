#!/usr/bin/env python3
"""Stand-in for a wrapper built before worker subtasks existed.

Usage: legacy_wrapper.py COMMAND [ARGS...]

Runs COMMAND as its delegate. Every engine frame is decoded and re-encoded
without the `subtasks` field, the way an older wrapper that deserializes into
its own request type drops fields it doesn't know. Delegate output goes
straight back to the engine.
"""

import json
import subprocess
import sys


def main():
    delegate = subprocess.Popen(sys.argv[1:], stdin=subprocess.PIPE, text=True)
    for line in sys.stdin:
        if not line.strip():
            continue
        frame = json.loads(line)
        frame.pop("subtasks", None)
        delegate.stdin.write(json.dumps(frame, separators=(",", ":")) + "\n")
        delegate.stdin.flush()
    delegate.stdin.close()
    sys.exit(delegate.wait())


if __name__ == "__main__":
    main()
