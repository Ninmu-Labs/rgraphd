// tree-sitter's runtime, unchanged, compiled with three parts of our own:
//
// - Reference counts without atomic instructions.
// - An allocator for the many small blocks of a syntax tree: a free list per size, no locks.
// - `length_add` field by field. Clang compiles the original to 32-bit writes that are at once read
//   back as 64 bits, which stalls the CPU several times for each token.
//
// The first two need a parser and its trees to stay on the thread that made them, so the Rust
// bindings here don't implement `Send` and `Sync` for them. A thread gives its memory back when its
// last block is freed; until then it keeps freed blocks for reuse.
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define TREE_SITTER_ATOMIC_H_
static inline size_t atomic_load(const volatile size_t *p) { return *p; }
static inline uint32_t atomic_inc(volatile uint32_t *p) { return ++*(uint32_t *)p; }
static inline uint32_t atomic_dec(volatile uint32_t *p) { return --*(uint32_t *)p; }

#define RG_STEP 16u
#define RG_CLASSES 65u
#define RG_SMALL ((RG_CLASSES - 1) * RG_STEP + 8)
#define RG_CHUNK (1u << 20)

// Before each block: its capacity in bytes. Up to RG_SMALL it came from a chunk, else from malloc.
typedef struct { uint64_t cap; } RgHead;
typedef struct RgFree { struct RgFree *next; } RgFree;
typedef struct RgChunk { struct RgChunk *next; uint64_t pad; } RgChunk;

static _Thread_local struct {
  RgFree *free[RG_CLASSES];
  char *at, *end;
  RgChunk *chunks;
  uint64_t live;
} rg;

static void rg_fail(size_t size) {
  fprintf(stderr, "rgraphd: could not allocate %zu bytes\n", size);
  abort();
}

static __attribute__((noinline)) void *rg_refill(size_t cap) {
  RgChunk *c = malloc(RG_CHUNK);
  if (!c) rg_fail(RG_CHUNK);
  c->next = rg.chunks;
  rg.chunks = c;
  rg.at = (char *)(c + 1);
  rg.end = (char *)c + RG_CHUNK;
  RgHead *h = (RgHead *)rg.at;
  rg.at += sizeof(RgHead) + cap;
  h->cap = cap;
  return h + 1;
}

static __attribute__((noinline)) void *rg_large(size_t size) {
  RgHead *h = malloc(sizeof(RgHead) + size);
  if (!h) rg_fail(size);
  h->cap = size;
  return h + 1;
}

static inline void *rg_malloc(size_t size) {
  rg.live++;
  if (size > RG_SMALL) return rg_large(size);
  // Capacities are 8, 24, 40, ...: with its head, each block takes a multiple of 16 bytes.
  size_t k = (size + 7) / RG_STEP, cap = k * RG_STEP + 8;
  RgFree *f = rg.free[k];
  if (f) {
    rg.free[k] = f->next;
    return f;
  }
  if ((size_t)(rg.end - rg.at) < sizeof(RgHead) + cap) return rg_refill(cap);
  RgHead *h = (RgHead *)rg.at;
  rg.at += sizeof(RgHead) + cap;
  h->cap = cap;
  return h + 1;
}

static __attribute__((noinline)) void rg_release(void) {
  for (RgChunk *c = rg.chunks; c;) {
    RgChunk *next = c->next;
    free(c);
    c = next;
  }
  memset(&rg, 0, sizeof rg);
}

static inline void rg_free(void *p) {
  if (!p) return;
  RgHead *h = (RgHead *)p - 1;
  if (h->cap > RG_SMALL) {
    free(h);
  } else {
    size_t k = h->cap / RG_STEP;
    ((RgFree *)p)->next = rg.free[k];
    rg.free[k] = p;
  }
  if (--rg.live == 0) rg_release();
}

static inline void *rg_calloc(size_t count, size_t size) {
  void *p = rg_malloc(count * size);
  memset(p, 0, count * size);
  return p;
}

static void *rg_realloc(void *p, size_t size) {
  if (!p) return rg_malloc(size);
  size_t cap = ((RgHead *)p - 1)->cap;
  if (size <= cap) return p;
  void *q = rg_malloc(size);
  memcpy(q, p, cap);
  rg_free(p);
  return q;
}

#define ts_malloc rg_malloc
#define ts_calloc rg_calloc
#define ts_realloc rg_realloc
#define ts_free rg_free

#define length_add ts__length_add
#include "./length.h"
#undef length_add
static inline Length length_add(Length a, Length b) {
  Length r;
  r.bytes = a.bytes + b.bytes;
  r.extent.row = a.extent.row + b.extent.row;
  r.extent.column = b.extent.column + (b.extent.row ? 0 : a.extent.column);
  return r;
}

// The Rust bindings free returned strings with this.
void rgraphd_ts_free(void *p) { rg_free(p); }

#include "./lib.c"
