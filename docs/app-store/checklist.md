# App Store Submission Checklist

Remaining steps in order (requires your Apple Developer login):

1. Decide final App Name (`Styrman` or a fallback from `docs/app-store/listing.md`) and pricing (Free vs Paid).
2. Create the app record in App Store Connect (`Apps → + → New App`) with Bundle ID `com.christoffermattssonlangseth.styrman`, primary language English, SKU `styrman`.
3. Complete Paid Apps Agreement, tax, and banking forms in App Store Connect → Business (only if charging for the app; skip if Free).
4. Run `ios/scripts/archive.sh` on your Mac to build a signed Release archive with a fresh build number.
5. Open Xcode → Window → Organizer, select the archive, and click **Distribute App → TestFlight & App Store → Distribute**.
6. Wait for build processing in App Store Connect, add yourself as an internal TestFlight tester, and smoke-test the Release build on a physical iPhone (pairing, demo mode, push notifications, voice, terminal).
7. Fill in App Store Connect listing fields (name, subtitle, promotional text, description, keywords, categories, URLs, copyright) from `docs/app-store/listing.md`.
8. Upload the 6 screenshots from `docs/app-store/screenshots/` under the 6.9" iPhone Display slot.
9. Complete the Age Rating questionnaire (all None → 4+) and App Privacy questionnaire (**Data Not Collected**) using `docs/app-store/listing.md`.
10. Paste the App Review notes from `docs/app-store/listing.md`, add your contact phone/email, select the tested build, and click **Add for Review → Submit to App Review**.
