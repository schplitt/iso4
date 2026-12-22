---
"@iso4/sandbox": patch
---

fix: `Request.body` and `Response.body` are now a readable stream whenever there is a body

Before, a buffered body reported `body === null`, so code that checks `request.body` before reading treated it as empty.
