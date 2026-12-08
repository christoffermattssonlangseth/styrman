# Releasing Styrman for Android

Styrman for Android isn't on Google Play. Each release is a signed APK attached to a
GitHub release tagged `android-v<major>.<minor>.<patch>`, built by
`.github/workflows/android-release.yml`. People install it from the release's link, and
the app tells them when a newer release is out (Settings › About, and a row at the top
of the session list) and opens its APK link.

## 1. Create the signing key (once)

Every release must be signed with the same key: Android installs an update only over an
app signed with the same key. If the key is lost, people have to uninstall the app (and
pair again) to install a new one. Keep the keystore and its passwords in a password
manager, with a backup.

```sh
keytool -genkeypair -v \
  -keystore styrman-release.jks -alias styrman \
  -keyalg RSA -keysize 4096 -validity 10000
```

`keytool` comes with any JDK (for example `/opt/homebrew/opt/openjdk@21/bin/keytool`).
It asks for a keystore password, then your name and organisation (shown in the
certificate), then a key password (pressing Return uses the keystore password).

Don't commit the keystore: `android/.gitignore` ignores `*.jks`, `*.keystore` and
`keystore.properties`.

To build a signed release on your own Mac, put the details in
`android/keystore.properties`:

```properties
storeFile=/absolute/path/to/styrman-release.jks
storePassword=…
keyAlias=styrman
keyPassword=…
```

Without it (or the `STYRMAN_KEYSTORE*` variables the workflow sets), `assembleRelease`
builds an unsigned APK, which is fine for checking that the release build works.

## 2. Add the secrets to GitHub (once)

In the repository: Settings › Secrets and variables › Actions › New repository secret.

| Secret | Value |
| --- | --- |
| `ANDROID_KEYSTORE_BASE64` | the keystore, base64: `base64 -i styrman-release.jks \| pbcopy` |
| `ANDROID_KEYSTORE_PASSWORD` | the keystore password |
| `ANDROID_KEY_ALIAS` | `styrman` (the alias above) |
| `ANDROID_KEY_PASSWORD` | the key password |
| `ANDROID_GOOGLE_SERVICES_JSON_BASE64` | optional: `android/app/google-services.json` from the Firebase project, base64. Without it the APK has no push notifications (the app can still keep its connection open in the background instead). |

The Mac side needs the matching Firebase service account to send pushes; see the push
setup for styrd.

## 3. Cut a release

1. Make sure `main` builds: `cd android && ./gradlew testDebugUnitTest assembleRelease`.
2. Tag the commit and push the tag:

   ```sh
   git tag android-v1.0.0
   git push origin android-v1.0.0
   ```

The workflow takes the version from the tag: `versionName` is `1.0.0` and `versionCode`
is `major × 1000000 + minor × 1000 + patch` (here `1000000`), so every later version has
a higher code, as Android requires for an update. Minor and patch must stay below 1000.
It runs the unit tests, builds the release with R8, signs it, and attaches
`styrman-1.0.0.apk` to the release `android-v1.0.0` (created if it doesn't exist; the
notes give the APK's SHA-256). The release isn't marked "latest", which stays with the Mac
release (`v*`). The R8 mapping file, for reading crash stack traces, is kept as the
workflow run's artifact.

The app's update check looks at the newest non-draft, non-prerelease `android-v*`
release with an `.apk` asset. Mark a release as a prerelease to keep it from being
offered.

## 4. What people see when they install

Send them the release page or the APK's link. On the phone:

1. The browser downloads `styrman-<version>.apk` and may warn that the file can harm the
   device. Choose Download anyway.
2. Opening it, Android says the browser isn't allowed to install unknown apps. Tap
   Settings, turn on Allow from this source, and go back.
3. Install. Google Play Protect may say it doesn't recognise the developer or app, or
   offer to scan it. Choose to scan or install anyway (the wording varies by Android
   version and phone maker). Play Protect might also send the app to Google for a scan.
4. Open Styrman, then pair with the Mac (`styr pair`) or try the demo. On Android 13 and
   later it asks to allow notifications after pairing.

Updates work the same way: the app shows Update available, the link downloads the new
APK, and Android installs it over the old one, keeping the pairing, because it's signed
with the same key.

## 5. Google's developer verification (check at release time)

Google has announced that apps installed on certified Android devices, including ones
installed from outside Google Play, must come from a developer verified with Google, rolling
out by country from 2026. Under it, the developer registers their identity and the
app's package name (`com.christoffermattssonlangseth.styrman`) with its signing key in
the Android Developer Console; an app from an unverified developer may be blocked
from installing, or need extra steps.

The rules, dates, countries and exceptions (for example a free tier for hobbyists, or a
way for experienced users to install unverified apps) have been changing. **Before each
release, check Google's current requirements** (search for "Android developer
verification") and whether this app's package and key need registering, so the people
you send the link to can still install it.
