# Browser tests that stalled

2026-11-30. All 14 browser tests of the React kit (`pnpm test:browser` in `ui/react`) failed several runs in a row, and then passed every time. They were not fixed, since nothing could make them fail again. This is what was found, and the check added so the next time says why.

## What was seen

- Every test stuck before its first click: Playwright had found the button, visible and enabled, and timed out "waiting for element to be visible, enabled and stable" after 10 seconds.
- The failure was not in the code. The commit before the change being tested failed in the same way, in a worktree of its own.
- The failing runs fell between 14:38 and 15:11, while the Mac's display was asleep (`pmset -g log`). From when the display came on, the whole suite passed six times out of six.

## What was tried

- The display was turned off (`pmset displaysleepnow`, which also locked the screen), and the suite ran at 0, 3, 5 and 8 minutes. Every run passed. The display being off and the screen locked are not enough, at least within 8 minutes. What else was different in that half hour is not known: a longer sleep, a power state that comes later, or something else running on the machine.
- Nothing had changed in the installed browsers or in `pnpm-lock.yaml`, other than the moved folders.

## Why a click waits for frames

Before it clicks, Playwright checks that the element has stopped moving by comparing where it is over two animation frames. A page that draws no frames never passes that check, so every click times out, and the timeout reads like a fault of the page.

## The check

`openPage` in `ui/react/test/browser/support.ts` now waits for the page to draw three frames, for up to 3 seconds, before it hands the page to a test. When the page draws fewer, the test fails at once with how many frames were drawn, the page's visibility and focus, and the question of the display. It was checked by stopping a page's frames on purpose:

```
Error: the page drew 0 of 3 frames in 3002 ms (visibility visible, focus true): Chromium is not drawing, so every click would time out. On a Mac, is the display asleep?
```

If that message appears, the cause is the machine and not the kit. If the tests time out at a click without it, the page was drawing and the cause is elsewhere.
