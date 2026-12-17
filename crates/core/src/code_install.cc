// Asks V8 again to install code compiled in the background. build.rs checks
// the V8 source this relies on.

#include <cstdint>

#include "v8-internal.h"
#include "v8-isolate.h"

// Exported by the prebuilt V8; declared here without the internal headers.
namespace v8::internal {
class StackGuard {
 public:
  enum InterruptFlag : uint32_t { INSTALL_CODE = 1 << 2, INSTALL_MAGLEV_CODE = 1 << 9 };
  void RequestInterrupt(InterruptFlag flag);
};
}  // namespace v8::internal

// A top-level lock clears V8's install requests, so they are asked again;
// drop this if V8 stops clearing them on relock.
extern "C" void iso4_request_code_install(v8::Isolate* isolate) {
  auto* guard = reinterpret_cast<v8::internal::StackGuard*>(
      reinterpret_cast<uint8_t*>(isolate) + v8::internal::Internals::kIsolateStackGuardOffset);
  guard->RequestInterrupt(static_cast<v8::internal::StackGuard::InterruptFlag>(
      v8::internal::StackGuard::INSTALL_CODE | v8::internal::StackGuard::INSTALL_MAGLEV_CODE));
}
