# Styrman push relay

The Cloudflare Worker delivers short push alerts to Android through Firebase
Cloud Messaging (FCM) and to iPhone through Apple Push Notification service
(APNs). Each Mac registers once and gets its own credentials. The relay limits
pushes to 200 per Mac per hour and registrations to 10 per IP per hour.

A session alert contains the phone's push token, a title such as “Codex ·
styrman”, a short status such as “Needs your approval”, and IDs the app can use
to look up the session or request on the Mac. Android alerts also carry the
Mac's name. Live Activity updates carry summary counts and up to three
agent · folder · status rows. Commands, code, and reply excerpts stay off the
relay.

It can also hold (optional: paired Macs watch each other without it) one timer per Mac for "your Mac went quiet" (`POST /v1/watch`, a
Durable Object): while agents work, the Mac keeps pushing the deadline back, and
if it stops, the relay sends the alert the Mac left (its name, a time and an agent
count) to the owner's phones. Deploying creates the Durable Object from
`wrangler.toml`; it works on the free plan.

## Set up Firebase for Android

1. Open the [Firebase console](https://console.firebase.google.com/), choose
   **Create a project**, name it, and finish setup. Google Analytics is optional.
2. On the project overview, click the Android icon to add an app. Enter
   `com.christoffermattssonlangseth.styrman` as the Android package name and
   click **Register app**. You can leave the SHA-1 field blank for push.
3. Click **Download google-services.json**. Put the file at
   `android/app/google-services.json` in the Android app checkout before building
   the app. Keep the filename exactly as shown. Use the Android app branch
   with FCM support. [Firebase Android setup](https://firebase.google.com/docs/android/setup)
4. In Firebase, open the gear menu, then **Project settings → Cloud Messaging**.
   Confirm that **Firebase Cloud Messaging API (V1)** is enabled. If it is disabled,
   follow the link to Google Cloud and enable the API for this project.
5. In **Project settings → Service accounts → Firebase Admin SDK**, click
   **Generate new private key**, then confirm with **Generate key**. Save the
   download as `~/Downloads/styrman-firebase-service-account.json` for the
   commands below. Keep this key private. [FCM HTTP v1 setup](https://firebase.google.com/docs/cloud-messaging/send/v1-api)

## Deploy the Worker

For a relay you already run, keep its existing Worker name, KV namespace ID,
and Apple settings in `wrangler.toml`, then skip the namespace creation step.
For a new relay, use a Cloudflare account with Workers enabled.

1. From the repository root, run:

   ```sh
   cd relay
   npm ci
   npx wrangler login
   ```

2. For a new relay, run `npx wrangler kv namespace create INSTALLS`. Copy the
   returned namespace ID into the `id` field under `[[kv_namespaces]]` in
   `wrangler.toml`.
3. Deploy the Worker and upload the Firebase service account as a Worker secret.
   Save the HTTPS Worker URL printed by Wrangler.

   ```sh
   npx wrangler deploy
   npx wrangler secret put FCM_SERVICE_ACCOUNT < ~/Downloads/styrman-firebase-service-account.json
   ```

4. If the relay should also serve iPhone notifications, set `APNS_KEY_ID`,
   `APNS_TEAM_ID`, and `APNS_TOPIC` in `wrangler.toml` for your Apple key and app.
   Deploy any changes to those settings, then upload the APNs key if the Worker
   does not already have it.

   ```sh
   npx wrangler deploy
   npx wrangler secret put APNS_KEY < ~/Downloads/AuthKey_NQ6KX5Y2L6.p8
   ```

   Use the path to your actual `.p8` file. Wrangler deploys each secret when
   you upload it. [Cloudflare Worker secrets](https://developers.cloudflare.com/workers/configuration/secrets/)

## Check Android delivery

On the Mac running a build with FCM support, register the Worker URL. Then open
the paired Android app and allow notifications. Run status and send a test.

```sh
styr push relay https://styrman-push-relay.YOUR-SUBDOMAIN.workers.dev
styr push status
styr push test
```

Status lists the Android phone with `(fcm)` after its name. The test should show
`Sent` and the phone should display a Styrman notification. If the Mac already
uses this Worker, you can reuse its relay registration.

For direct development delivery, use the same project's service account key on
the Mac. A direct key takes precedence for its platform.

```sh
styr push setup --fcm ~/Downloads/styrman-firebase-service-account.json
styr push status
styr push test
```

## Tests

```sh
cd relay
npm test
```
