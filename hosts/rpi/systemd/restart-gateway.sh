#!/bin/sh
# The update agent's --restart-command: starts the gateway from the release that
# is active now. `restart` also starts a gateway that is not running.
exec systemctl restart nixy-gateway.service
