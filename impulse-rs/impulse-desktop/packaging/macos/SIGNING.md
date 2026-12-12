# Signing and notarizing Impulse.app

The `Build desktop app` jobs in `.github/workflows/release.yml` sign `Impulse.app` with a
Developer ID Application certificate, turn on the hardened runtime, sign the DMG, notarize it
with Apple and staple the ticket. All of it is driven by GitHub Actions secrets. With none of
the secrets set (forks, Dependabot, or before they are added) the jobs build the unsigned DMGs
exactly as before, and the release notes keep the Gatekeeper warning.

| Event | Secrets present | Result |
|---|---|---|
| Pull request, fork, Dependabot | none | unsigned DMGs (today's behaviour) |
| Pull request from this repo | signing | signed, hardened runtime, not notarized |
| `v*` tag | signing + notarization | signed, notarized, stapled; release notes say so |
| `v*` tag | signing only | job fails: a signed release must be notarized |
| Manual run (Actions > Release > Run workflow) | signing + notarization | signed and notarized, no release published |
| Any | an incomplete set | job fails and names the missing secret |

## Secrets to add

Add them under the repository's Settings > Secrets and variables > Actions > New repository
secret, or with `gh secret set NAME < file`. Never paste them into an issue, PR or chat.

### Signing (all three required)

| Secret | What it holds |
|---|---|
| `MACOS_CERTIFICATE_P12_BASE64` | Developer ID Application certificate and private key, exported as `.p12`, base64-encoded |
| `MACOS_CERTIFICATE_PASSWORD` | the password you set when exporting the `.p12` |
| `APPLE_TEAM_ID` | your 10-character Apple Developer team ID |
| `MACOS_SIGNING_IDENTITY` | optional: the identity name or SHA-1 to use if the `.p12` holds more than one; by default the job uses its Developer ID Application identity for `APPLE_TEAM_ID` |

### Notarization (one of the two sets)

Preferred, an App Store Connect API key:

| Secret | What it holds |
|---|---|
| `APP_STORE_CONNECT_API_KEY_P8_BASE64` | the downloaded `AuthKey_<KEYID>.p8`, base64-encoded |
| `APP_STORE_CONNECT_KEY_ID` | the key's Key ID |
| `APP_STORE_CONNECT_ISSUER_ID` | the Issuer ID shown above the key list |

Or an Apple ID with an app-specific password (uses `APPLE_TEAM_ID` too):

| Secret | What it holds |
|---|---|
| `APPLE_ID` | the Apple Account email on the developer team |
| `APPLE_APP_SPECIFIC_PASSWORD` | an app-specific password for that account |

## How to make each one

1. **Team ID.** developer.apple.com > Account > Membership details > Team ID.
2. **Developer ID Application certificate.** Only the team's Account Holder can create one.
   In Xcode: Settings > Accounts > select the team > Manage Certificates > + > Developer ID
   Application. Or on developer.apple.com > Certificates, IDs & Profiles > Certificates > +,
   upload a certificate signing request made in Keychain Access (Certificate Assistant >
   Request a Certificate From a Certificate Authority > Saved to disk).
3. **Export the `.p12`.** In Keychain Access > login > My Certificates, find
   "Developer ID Application: <name> (<TEAMID>)", expand it to check the private key is under
   it, right-click > Export > Personal Information Exchange (.p12), and set a strong password.
   Then:

   ```bash
   base64 -i DeveloperID.p12 | gh secret set MACOS_CERTIFICATE_P12_BASE64
   gh secret set MACOS_CERTIFICATE_PASSWORD     # prompts; paste the export password
   gh secret set APPLE_TEAM_ID                  # prompts; paste the team ID
   ```

   Delete the exported `.p12` afterwards; the certificate stays in your keychain.
4. **App Store Connect API key (preferred).** App Store Connect > Users and Access >
   Integrations > App Store Connect API > Team Keys > +. Give it the Developer role. Download
   the `.p8` (Apple lets you download it once), and note the Key ID and the Issuer ID:

   ```bash
   base64 -i AuthKey_XXXXXXXXXX.p8 | gh secret set APP_STORE_CONNECT_API_KEY_P8_BASE64
   gh secret set APP_STORE_CONNECT_KEY_ID
   gh secret set APP_STORE_CONNECT_ISSUER_ID
   ```

5. **Or an app-specific password.** account.apple.com > Sign-In and Security >
   App-Specific Passwords > +, then `gh secret set APPLE_ID` and
   `gh secret set APPLE_APP_SPECIFIC_PASSWORD`.

## Check it

After adding the secrets, run the workflow by hand: Actions > Release > Run workflow on
`main`. Each `Build desktop app` job should log `notarize=true`, `notary status: Accepted`,
`The staple and validate action worked!` and `source=Notarized Developer ID`. The manual run
publishes nothing. Download a DMG from the run's artifacts and open it on a Mac: it should
open without the "cannot be opened" dialog.

## What the job does

`scripts/macos-signing.sh` holds the steps so they can be read and linted outside YAML:

- `detect` decides sign and notarize from which secrets are set and the event.
- `keychain-setup` creates a throwaway keychain in `$RUNNER_TEMP`, imports the `.p12`
  (and Apple's Developer ID G2 intermediate if the runner lacks it), and picks the identity.
- `scripts/build-macos-app.sh --codesign-identity` signs `impulse-rs` and `ion`, then the app
  with `Impulse.entitlements` (hardened runtime, secure timestamp), verifies the runtime flag
  on every binary, and signs the DMG. The launch smoke then runs on the signed app.
- `notarize` submits the DMG with `xcrun notarytool --wait`, prints Apple's log on rejection,
  staples and validates the ticket, and checks both the DMG and the app with `spctl`.
- `keychain-cleanup` deletes the keychain and any decoded key file, even when a step failed.

## Notes

- `Impulse.entitlements` is empty on purpose; its comment says why. Add an entitlement only
  with the failure that needs it.
- The bundle identifier is still `com.impulse.ai`, carried over from the legacy bundle (see
  `README.md` here). Developer ID notarization does not require registering it, but change it
  to one you own before the first signed release if you want it to stay stable.
- A Developer ID Application certificate lasts five years. Apps signed with a timestamp keep
  launching after it expires; only new builds need a renewed certificate and updated secrets.
