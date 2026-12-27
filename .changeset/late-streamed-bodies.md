---
"@iso4/sandbox": patch
---

fix(sandbox): streamed bodies that arrive as their run ends no longer hang or stay open

Reading a streamed result body now fails if the connection was lost, or the run ended, just before the result reached the caller; it could wait forever. A streamed body that a host function returns after its run is over is now cancelled in every case, instead of keeping its source open.
