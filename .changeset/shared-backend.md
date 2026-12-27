---
"@iso4/sandbox": minor
---

feat(sandbox)!: all sandboxes of one app share one sandbox process, also in threads and Node cluster workers

Breaking: a crash now fails the runs of every sandbox of the app, and the same prepared code under the same `id` shares module state between sandboxes, so a run stopped in the middle of its code can fail runs of another sandbox with `ERR_INSTANCE_RESET`. `memoryBudgetMb`, `hostReserveMb`, `binaryPath` and the package version must be the same in all of them (an option you leave out takes the running value), and `hostReserveMb` must cover all Node processes of the app.
