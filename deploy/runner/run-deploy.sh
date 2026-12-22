#!/bin/sh
# The runner's side of a deploy: asks the host for one release through the
# restricted key and exits with deploy.sh's code (docs/deploy-runner.md).
#
# usage: run-deploy.sh vX.Y.Z [deploy.sh option...]
#
# From the environment, all paths and names, never a secret:
#   DEPLOY_TARGET       user@host (default gitquarry-deploy@127.0.0.1)
#   DEPLOY_PORT         its sshd port (default 22)
#   DEPLOY_KEY          private key file (default: the unit's `deploy_key`
#                       credential, $CREDENTIALS_DIRECTORY/deploy_key)
#   DEPLOY_KNOWN_HOSTS  the pinned host key
#                       (default /etc/gitquarry-runner/known_hosts)
#
# Exit 0 to 4 are deploy.sh's. 255 is ssh's own: the deploy may still be
# running or done, so read deploy.log on the host before trying again.

set +x
set -eu

[ $# -ge 1 ] || {
    echo "usage: run-deploy.sh vX.Y.Z [deploy.sh option...]" >&2
    exit 2
}
tag=$1
shift
KEY=${DEPLOY_KEY:-${CREDENTIALS_DIRECTORY:?set DEPLOY_KEY or run it from the unit}/deploy_key}

# No user or system ssh config, agent or known_hosts: only the pinned host
# and this key count. deploy.sh checks every argument again on its side.
exec ssh -T -F /dev/null -i "$KEY" -p "${DEPLOY_PORT:-22}" \
    -o IdentitiesOnly=yes -o IdentityAgent=none -o BatchMode=yes \
    -o StrictHostKeyChecking=yes -o GlobalKnownHostsFile=/dev/null \
    -o UserKnownHostsFile="${DEPLOY_KNOWN_HOSTS:-/etc/gitquarry-runner/known_hosts}" \
    -o ServerAliveInterval=30 \
    "${DEPLOY_TARGET:-gitquarry-deploy@127.0.0.1}" -- --tag "$tag" "$@"
