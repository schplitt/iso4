// rusty_v8's RustAllocator with MaxAllocationSize read from the budget state:
// V8 checks it before reserving and throws a RangeError above it.
// Remove with our own V8 build (Cloudflare external-memory patch).

#include <cstddef>

#include "v8-array-buffer.h"

namespace {

// Same layout as rusty_v8's `#[repr(C)] RustAllocatorVtable`.
struct Vtable {
  void* (*allocate)(void* handle, size_t length);
  void* (*allocate_uninitialized)(void* handle, size_t length);
  void (*free)(void* handle, void* data, size_t length);
  void (*drop)(void* handle);
  // Always null here: MaxAllocationSize below reads `max_` instead.
  size_t (*max_allocation_size)(void* handle);
};

class BudgetAllocator final : public v8::ArrayBuffer::Allocator {
 public:
  BudgetAllocator(void* handle, const Vtable* vtable, const size_t* max)
      : handle_(handle), vtable_(vtable), max_(max) {}
  ~BudgetAllocator() override { vtable_->drop(handle_); }

  void* Allocate(size_t length) override {
    return vtable_->allocate(handle_, length);
  }
  void* AllocateUninitialized(size_t length) override {
    return vtable_->allocate_uninitialized(handle_, length);
  }
  void Free(void* data, size_t length) override {
    vtable_->free(handle_, data, length);
  }
  // `max_` is an AtomicUsize in the handle's state, alive until `drop`.
  size_t MaxAllocationSize() const override {
    return __atomic_load_n(max_, __ATOMIC_RELAXED);
  }

 private:
  void* handle_;
  const Vtable* vtable_;
  const size_t* max_;
};

}  // namespace

extern "C" v8::ArrayBuffer::Allocator* iso4_new_budget_allocator(
    void* handle, const Vtable* vtable, const size_t* max) {
  return new BudgetAllocator(handle, vtable, max);
}
