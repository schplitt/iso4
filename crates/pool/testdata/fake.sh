#!/bin/sh
# Becomes the test `fake_child` of the program that the file `fake` in the pool
# directory names. Its mode is the key ($8) up to the first dash.
export ISO4_TEST_FAKE_SOCKET="$2" ISO4_TEST_FAKE_ID="$4" ISO4_TEST_FAKE_KEY="$8" ISO4_TEST_FAKE_MODE="${8%%-*}"
exec "$(cat "${2%/*/sock}/fake")" --exact slot::tests::fake_child
