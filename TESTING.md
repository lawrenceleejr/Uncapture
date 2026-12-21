# Testing on the Mac

Everything above PhotoKit is tested automatically on Linux against a folder
of JPEGs (see README). What follows needs a Mac with a real Photos library.
Use a **test album of throwaway photos** for anything that deletes.

The PhotoKit code is type-checked against the real macOS bindings and built
by CI on macOS, but it hasn't run against a library yet. Go through the
first section before relying on it.

## 1. First run (the plan's Milestone 0)

Build from source (`npm ci && npm run app`) or open the `.dmg` from CI.

- [ ] **The .dmg window** shows the three steps on its background, Uncapture
      and the Applications link side by side, and the "Privacy &
      Security" shortcut below, all labels readable and nothing cut off.
- [ ] **Blocked, then allowed.** After dragging to Applications, opening
      Uncapture is blocked. Double-clicking "Privacy & Security" in the .dmg
      opens System Settings at Privacy &
      Security, where "Open Anyway" is listed for Uncapture. If the shortcut
      opens the wrong page (or nothing), note the macOS version: ______

- [ ] **Permission prompt.** The first screen says Uncapture needs to see
      the library. `↵` shows macOS's prompt, with the text "Uncapture shows
      your photos in groups…". Allow: the start screen appears with the
      chart of photos per month.
- [ ] **Metadata fetch speed.** The terminal (`npm run app`) prints
      `read N photos and videos in M ms`; `/api/state` shows
      `library.fetchMs`. The plan's target is under 2 s for 100,000 on an
      M1. Write down N and M: ______
- [ ] **Newest photos.** In the viewer, `End` shows the newest cluster. Its
      times match Photos (Info, `⌘I`).
- [ ] **Thumbnails** show at once; sharper pictures follow. With "Optimize
      Mac Storage" on, nothing should download while flipping.
- [ ] **Large view and actual pixels.** `Space`, then `Z` on a photo that's
      only in iCloud: the hairline at the top and "Downloading the original
      from iCloud · N%" move, then the full picture shows.
- [ ] **Video.** A cluster with a video: `Space` plays it.
- [ ] **Hide.** `H` on a photo: it leaves the grid at once and is in
      Photos' Hidden album. `B`: it's back, in its cluster, with the focus on
      it; no longer hidden in Photos. Hide two, quit, open again: `B` `B`
      shows both again, the second first.
- [ ] **Undo.** Keep, `D`, `S` on a few photos in different clusters, then
      `B` repeatedly: each goes back, on its photo; the ♥ goes in Photos too.
- [ ] **Which way up.** Portrait iPhone photos and portrait videos are
      upright in the grid, the timeline preview, Review and the large view.
      Open one large and come back: the grid shows it whole, not cropped.
      If one is still sideways, `npm run app` and note it (which camera,
      edited or not).
- [ ] **Loupe.** `` ` ``, then move over a photo: the loupe shows the
      original sharp at 100 %; scroll for 200 %.
- [ ] **Delete three.** In the test album's dates, keep one photo of a
      cluster of four (`1`), `R`, `↵`. The first time, the short
      explanation shows; `↵` again. macOS asks to confirm deleting 3. Allow:
      "Deleted 3. They're in Recently Deleted…". The three are in Recently
      Deleted in Photos.
- [ ] **Back where you were.** In the large view on a cluster, keep one, `R`,
      delete: after macOS's confirmation you're back in the large view on
      the same photo, same filters, with "… cleared" over it.
- [ ] **Cancel.** Do it again and choose Don't Allow in macOS's dialog:
      "Nothing was deleted: the confirmation was cancelled."
- [ ] **Undo.** Delete a few in one batch: an edited photo, a Live Photo,
      a video, a ♥ photo in an album of your own (marked with `D`). Review
      shows "Keeping a copy of each… N of M" first. Then `B`: "N photos put
      back". In Photos each is back at its date, the edited one still
      edited (and revertible), the Live Photo live, the ♥ and the album
      there, the place on the map. Back in Uncapture they're kept (amber).
      Note anything lost.
- [ ] **Undo, from iCloud.** With "Optimize Mac Storage" on, delete photos
      that are only in iCloud: the copies download first (watch the count),
      and undo still works.
- [ ] **Library changes.** Delete a photo in Photos while Uncapture is open,
      come back to Uncapture: it's gone from the cluster (within ~10 s).
- [ ] **Burst.** A burst shows all its frames in one cluster, even at 5 s.
- [ ] **Favorites.** In a cluster with a ♥ photo, keep another: the favorite
      isn't dimmed. `X` on it marks it, with a warning.
- [ ] **Sharp copies for a day.** With "Optimize Mac Storage" on, open a
      day in daily cleanup (`T`, `↵`). The footer counts "sharper copies
      from iCloud: N of M"; photos that were blurry turn sharp as they
      arrive, without flicker. Reopening the day is sharp at once.
- [ ] **Locations.** A cluster taken somewhere known: the line under each
      photo names the place and its coordinates (the name can take a second
      to arrive); photos without a geotag have an empty line, and clusters
      with no geotags have one caption line. In
      `npm start`/`--serve` mode only the coordinates show (Apple's geocoder
      answers on the app window's main thread).
- [ ] **Videos only.** `V` shows every video, singles too; `Space` plays one.
- [ ] **Screenshots only.** `P` shows every screenshot (singles too).
- [ ] **Share.** `E` on a photo: the share sheet opens beside it; send one to
      yourself in Messages. It arrives as the photo, edits included. In the
      large view too. An iCloud-only photo shows "Getting the photo ready…"
      first.
- [ ] **Drag out.** Drag a photo from the grid into a Finder window, and one
      from the large view into Messages: each drops as its file. A click
      (no drag) still opens the large view.
- [ ] **Sharp in the grid.** With "Optimize Mac Storage" on, flip through
      older photos in the grid: they turn sharp (an iCloud fetch when the
      Mac only has a small copy). `Space` on one and back: it stays sharp.
- [ ] **Hearts.** `S` on a photo: it's a favorite in Photos at once (♥ in
      Photos too). Note whether macOS asks to allow the change: ______
      `S` again takes it off.
- [ ] **Daily cleanup log.** With daily cleanup on (`T`), keep one photo of
      a cluster, Review, delete. Back on the start screen, today's day in the
      calendar is filled in and lists today's date with the count.
- [ ] **Sizes.** Review says "about N MB". If it's far from what Photos
      shows (Info), the undocumented `fileSize` key isn't there and it's
      estimating from pixels.

## Memory cards

- [ ] **Which cards.** With a camera's card in a reader, `I` lists it by its
      volume name ("EOS_DIGITAL"), "SD card · 64.0 GB · disk4"; a USB
      stick shows too. Take the card out: it goes from the list in 2 s.
- [ ] **Password.** `↵`: the card is unmounted (it leaves the Finder's
      sidebar), macOS asks for an administrator's password, and the card's
      start screen opens. Cancel the password: the picker says so, and
      nothing else happens.
- [ ] **Reading.** The card row fills in while the card is read, the time
      left is about right (a USB 3 reader: 80–90 MB/s), and photos appear
      in the clusters while it reads. Compare the count with the camera's
      own count of what's on the card, plus what was deleted.
- [ ] **Deleted photos.** Take 5 photos, delete 2 in the camera, read the
      card: all 5 are found. Format the card in the camera (a quick
      format), read it again: they're still found.
- [ ] **RAW+JPEG.** A card shot in RAW+JPEG shows one photo per shot
      ("RAW+JPEG"); its preview is the JPEG. RAW only: the RAW's embedded
      preview shows, upright for a portrait shot. Check each camera make
      you have (Canon CR2 and CR3, Nikon NEF, Sony ARW, Fujifilm RAF).
- [ ] **Rescue into a folder.** Keep a few, `R`, `↵`: they're in
      ~/Pictures/Rescued/<card> <date>/, open in Preview, the RAWs too;
      Show in Finder opens the folder.
- [ ] **Rescue into Photos.** `⇧↵`: they're in Photos with the right date
      and place; a RAW+JPEG pair is one item with "RAW" on it (if Photos
      won't take the pair, the JPEG alone goes in: check which).
- [ ] **Nothing written.** After all this, the card mounts as before and
      the camera shows the same photos.
- [ ] **Again.** `I` back to Photos, put the card back, `I`, `↵`: it opens at
      once (read before), the marks still there.
- [ ] **A failing card**, if you have one: the read goes on to the end and
      says how much couldn't be read.

## 2. Denied, and updates

- [ ] In System Settings → Privacy & Security → Photos, turn Uncapture off.
      Uncapture's first screen says it isn't allowed, with "Open Privacy
      Settings" (`↵`), which opens that page. Turn it back on and return:
      the start screen comes back by itself.
- [ ] **Re-prompt after an update.** Install a newer build over the old
      one. Expected (ad-hoc signing): macOS asks for Photos access again.
      Record what actually happens: ______

## 3. Things to find out

- [ ] **iCloud Shared Library.** PhotoKit has no public flag for it, so
      Uncapture can't tell those photos apart yet (they're excluded only in
      the fake library). With a Shared Library, check whether its photos
      appear, and whether deleting one would remove it for everyone. Until
      then, don't use Uncapture on a library with a Shared Library.
- [ ] **Hidden photos** don't appear (they're never fetched).
- [ ] **Time zones.** PhotoKit doesn't say which zone a photo was taken in,
      so times show in the Mac's zone. Clustering uses absolute time, so a
      trip abroad clusters correctly; only the clock shown (and which day
      counts as "on this day") follows the Mac's zone.

## 4. The rest of the app

- [ ] The Mac menu bar has Flip and Keep, Look Closely, Clusters and
      Filters, Review and Delete, Memory Card; each item does what its key
      does.
- [ ] `F` and the green button both go full screen; the bar and footer
      appear when the mouse is near the top or bottom.
- [ ] Flipping feels instant on a 9-photo cluster, and with `→` held down.

## Type-checking the Mac code on Linux

`cargo check --no-default-features --target aarch64-apple-darwin` checks
the PhotoKit code (`rustup target add aarch64-apple-darwin`). For the full
app, Tauri's dependencies compile a small Objective-C file; `cargo check`
never links, so a stub compiler that writes an empty object file is enough:
point `CC_aarch64_apple_darwin` at a script that creates the file after `-o`
or `-Fo`, and set `AR_aarch64_apple_darwin=ar`.
