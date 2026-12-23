#!/bin/sh
# Container entrypoint: first-run account bootstrap, optional SMTP relay, then the server.
set -eu
DATA="${LIDAR_DATA:-/data}"
mkdir -p "$DATA/server"

if [ ! -s "$DATA/accounts.json" ]; then
  umask 077
  lidar accounts --store "$DATA/accounts.json" init > "$DATA/FIRST_RUN_CREDENTIALS.txt"
  echo "=============================================================="
  echo " First run: admin and testlogin accounts were created."
  echo " Read the one-time passwords, store them safely, then delete the file:"
  echo "   docker compose exec app cat $DATA/FIRST_RUN_CREDENTIALS.txt"
  echo "   docker compose exec app rm  $DATA/FIRST_RUN_CREDENTIALS.txt"
  echo "=============================================================="
fi

MAIL_CMD="${LIDAR_MAIL_COMMAND:-}"
if [ -n "${SMTP_HOST:-}" ]; then
  umask 077
  cat > /tmp/msmtprc <<RC
defaults
auth ${SMTP_AUTH:-on}
tls on
tls_trust_file /etc/ssl/certs/ca-certificates.crt
account relay
host ${SMTP_HOST}
port ${SMTP_PORT:-587}
tls_starttls ${SMTP_STARTTLS:-on}
user ${SMTP_USER:-}
password ${SMTP_PASSWORD:-}
from ${SMTP_FROM:-no-reply@localhost}
account default : relay
RC
  MAIL_CMD="msmtp -C /tmp/msmtprc -t"
fi

set -- serve --addr "${LIDAR_ADDR:-0.0.0.0:8080}" --data "$DATA/server" --accounts "$DATA/accounts.json" \
  --static-dir "${LIDAR_STATIC:-/app/web}" --workers "${LIDAR_WORKERS:-1}" --base-url "${LIDAR_BASE_URL:-http://localhost:8080}"
[ "${LIDAR_TRUST_PROXY:-1}" = "1" ] && set -- "$@" --trust-proxy
[ "${LIDAR_OPEN_SIGNUP:-0}" = "1" ] && set -- "$@" --open-signup
[ -n "${LIDAR_PAYMENT_LINK:-}" ] && set -- "$@" --payment-link "$LIDAR_PAYMENT_LINK"
[ -n "$MAIL_CMD" ] && set -- "$@" --mail-command "$MAIL_CMD"
# LIDAR_STRIPE_WEBHOOK_SECRET is read from the environment by the server itself
exec lidar "$@"
