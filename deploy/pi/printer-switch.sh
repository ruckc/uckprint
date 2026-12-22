#!/bin/sh
# Switch a printer between uckprint and its OctoPrint container without restarting either service.
# Usage: printer-switch.sh <ender5|a350> <uckprint|octoprint|status>
# Run from the compose project directory (/home/ruckc). Refuses to release a printer that uckprint is printing on.
set -eu
P="--profile ender5 --profile a350 --profile uckprint"
printer=${1:?printer id (ender5 or a350)}
to=${2:?uckprint, octoprint or status}
case "$printer" in ender5|a350) ;; *) echo "unknown printer $printer" >&2; exit 2 ;; esac
case "$to" in
  uckprint)
    # OctoPrint does not lock the port, so it must be stopped before uckprint opens it.
    docker compose $P stop "$printer"
    docker exec uckprint uckprint printer claim "$printer"
    ;;
  octoprint)
    docker exec uckprint uckprint printer release "$printer"   # fails (exit 1) while a print runs
    sleep 2                                                      # uckprint closes the port within ~1 s
    docker compose $P start "$printer"
    ;;
  status)
    docker exec uckprint uckprint printer status
    docker compose $P ps "$printer"
    exit 0
    ;;
  *) echo "target must be uckprint, octoprint or status" >&2; exit 2 ;;
esac
docker exec uckprint uckprint printer status
