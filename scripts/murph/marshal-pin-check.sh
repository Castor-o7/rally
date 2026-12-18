#!/usr/bin/env bash
# marshal-pin-check (MAR-121): is the running Marshal the build the lamplighter deployed?
# See marshal_pin_check.py for what it checks and its settings. Run it as the last step of
# every Marshal deploy, and from marshal-pin-check.timer. Exits 1 while the alarm is up.
exec python3 -I "$(cd "$(dirname "$0")" && pwd)/marshal_pin_check.py" "$@"
