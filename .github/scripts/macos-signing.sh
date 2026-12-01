#!/usr/bin/env bash
# Makes the CallOut code signing certificate available to the Tauri build on a macOS runner.
#
# Why: an ad-hoc signature ("-") gives every build a different code identity (its cdhash), so
# macOS treats each update as a new app: microphone / Input Monitoring permissions are asked
# again and the Dock shows a second icon. Signing every release with the same certificate gives
# a stable identity ("identifier … and certificate root = H…") that survives updates.
#
# The certificate is self-signed ("CallOut Code Signing", made in Keychain Access), not an Apple
# Developer ID, so Gatekeeper still asks for "Open Anyway" on the first install and nothing is
# notarized. Tauri's own APPLE_CERTIFICATE import only accepts Apple certificate names
# ("Developer ID Application: …"), so the certificate is imported here and only
# APPLE_SIGNING_IDENTITY is handed to the build (it overrides `signingIdentity` in
# tauri.macos.conf.json).
#
# Input (environment): APPLE_CERTIFICATE (base64 .p12), APPLE_CERTIFICATE_PASSWORD,
# APPLE_SIGNING_IDENTITY (the certificate's name). Without them (secrets not set, pull requests
# from forks) nothing happens and the build stays ad-hoc signed.
set -euo pipefail

if [[ -z "${APPLE_CERTIFICATE:-}" || -z "${APPLE_SIGNING_IDENTITY:-}" ]]; then
  echo "No signing certificate in the secrets: the app stays ad-hoc signed."
  exit 0
fi

keychain="$RUNNER_TEMP/callout-signing.keychain-db"
p12="$RUNNER_TEMP/callout-signing.p12"
pem="$RUNNER_TEMP/callout-signing.pem"
keychain_password="$(openssl rand -hex 16)"

printf '%s' "$APPLE_CERTIFICATE" | base64 --decode > "$p12"

security create-keychain -p "$keychain_password" "$keychain"
security set-keychain-settings -lut 21600 "$keychain"
security unlock-keychain -p "$keychain_password" "$keychain"
security import "$p12" -k "$keychain" -P "${APPLE_CERTIFICATE_PASSWORD:-}" -f pkcs12 -T /usr/bin/codesign
rm -f "$p12"
# Let codesign use the key without a UI prompt.
security set-key-partition-list -S apple-tool:,apple:,codesign: -s -k "$keychain_password" "$keychain" > /dev/null
# Add the keychain to the search list (codesign looks there), keeping the existing ones.
# shellcheck disable=SC2046
security list-keychains -d user -s "$keychain" $(security list-keychains -d user | tr -d '"')

# A self-signed certificate is not trusted by default; trust it for code signing on this runner.
security find-certificate -c "$APPLE_SIGNING_IDENTITY" -p "$keychain" > "$pem"
sudo security add-trusted-cert -d -r trustRoot -p codeSign -k /Library/Keychains/System.keychain "$pem"
rm -f "$pem"

security find-identity -v -p codesigning "$keychain"
if ! security find-identity -v -p codesigning "$keychain" | grep -qF "\"$APPLE_SIGNING_IDENTITY\""; then
  echo "::error::No valid code signing identity named \"$APPLE_SIGNING_IDENTITY\" in the imported certificate"
  exit 1
fi

echo "APPLE_SIGNING_IDENTITY=$APPLE_SIGNING_IDENTITY" >> "$GITHUB_ENV"
echo "Signing with \"$APPLE_SIGNING_IDENTITY\"."
