// SPDX-License-Identifier: AGPL-3.0-or-later
// What a Unity game's main and job threads do, as plain C. Sums must be equal on every ABI: only + - * / sqrt and compares on floats (IEEE 754 exact), no libm, no NaN, built with -ffp-contract=off.
#include "workloads.h"

#include <linux/futex.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#define NOINLINE __attribute__((noinline))

// Sizes: one frame of all workloads spends its translated time about as Temple Run's main thread does (translated code / block finding / soft-float / rest = 37 / 28 / 12 / 23 % there).

// Untimed frames before the timed ones: the translator's first pass over the code.
#define WL_WARM 8

// ---- fixed-seed input

static uint32_t rng_state;

static uint32_t rnd(void) {
  uint32_t x = rng_state;
  x ^= x << 13;
  x ^= x >> 17;
  x ^= x << 5;
  return rng_state = x;
}

// [-1, 1), exact in a float: 20 bits over a power of two
static float rndf(void) { return (float)((int32_t)(rnd() >> 12) - (1 << 19)) / (float)(1 << 19); }

uint32_t wl_mix(uint32_t h,const void *data, size_t bytes) {
  const uint8_t *p = data;
  for (size_t i = 0; i + 4 <= bytes; i += 4) {
    uint32_t w;
    memcpy(&w, p + i, 4);
    h = (h ^ w) * 16777619u;
    h ^= h >> 15;
  }
  return h;
}

#define mix wl_mix

// ---- 4 floats:NEON on arm64, SSE on x86_64, four scalars on rv64gc (no vector unit) and in the scalar build

#ifdef WL_SCALAR
typedef struct {
  float f[4];
} v4;
#define V4_OP(name, op)                                                                              \
  static inline v4 name(v4 a, v4 b) {                                                                \
    return (v4){{a.f[0] op b.f[0], a.f[1] op b.f[1], a.f[2] op b.f[2], a.f[3] op b.f[3]}};            \
  }
static inline v4 v4_load(const float *p) { return (v4){{p[0], p[1], p[2], p[3]}}; }
static inline void v4_store(float *p, v4 v) {
  p[0] = v.f[0];
  p[1] = v.f[1];
  p[2] = v.f[2];
  p[3] = v.f[3];
}
static inline v4 v4_all(float x) { return (v4){{x, x, x, x}}; }
static inline float v4_at(v4 v, int i) { return v.f[i]; }
#else
typedef float v4 __attribute__((vector_size(16)));
// element alignment, as `ld1/st1 {v.4s}`: the 16-byte accesses at 4 mod 8 Unity makes
typedef float v4u __attribute__((vector_size(16), aligned(4), may_alias));
#define V4_OP(name, op)                                                                              \
  static inline v4 name(v4 a, v4 b) { return a op b; }
static inline v4 v4_load(const float *p) { return *(const v4u *)p; }
static inline void v4_store(float *p, v4 v) { *(v4u *)p = v; }
static inline v4 v4_all(float x) { return (v4){x, x, x, x}; }
static inline float v4_at(v4 v, int i) { return v[i]; }
#endif
V4_OP(v4_add, +)
V4_OP(v4_mul, *)

static inline v4 v4_mla(v4 a, v4 b, v4 c) { return v4_add(a, v4_mul(b, c)); }

typedef struct {
  v4 c[4];
} m4;

static NOINLINE void m4_mul(m4 *out, const m4 *a, const m4 *b) {
  for (int i = 0; i < 4; i++) {
    v4 c = b->c[i];
    v4 r = v4_mul(a->c[0], v4_all(v4_at(c, 0)));
    r = v4_mla(r, a->c[1], v4_all(v4_at(c, 1)));
    r = v4_mla(r, a->c[2], v4_all(v4_at(c, 2)));
    out->c[i] = v4_mla(r, a->c[3], v4_all(v4_at(c, 3)));
  }
}

static void m4_from_trs(m4 *m, const float *q, const float *t, float s) {
  float x = q[0], y = q[1], z = q[2], w = q[3];
  float c0[4] = {(1 - 2 * (y * y + z * z)) * s, 2 * (x * y + z * w) * s, 2 * (x * z - y * w) * s, 0};
  float c1[4] = {2 * (x * y - z * w) * s, (1 - 2 * (x * x + z * z)) * s, 2 * (y * z + x * w) * s, 0};
  float c2[4] = {2 * (x * z + y * w) * s, 2 * (y * z - x * w) * s, (1 - 2 * (x * x + y * y)) * s, 0};
  float c3[4] = {t[0], t[1], t[2], 1};
  m->c[0] = v4_load(c0);
  m->c[1] = v4_load(c1);
  m->c[2] = v4_load(c2);
  m->c[3] = v4_load(c3);
}

static void quat_random(float *q) {
  float n;
  do {
    for (int i = 0; i < 4; i++) q[i] = rndf();
    n = q[0] * q[0] + q[1] * q[1] + q[2] * q[2] + q[3] * q[3];
  } while (n < 0.1f);
  n = 1.0f / __builtin_sqrtf(n);
  for (int i = 0; i < 4; i++) q[i] *= n;
}

// ---- anim: Hermite curves over keyframes laid out as Unity's (stride 0x58 / 0x44, vectors at +4)

typedef struct {
  float time, value[4], in[4], out[4];
  int32_t mode;
  float in_weight[4], out_weight[4];
} quat_key;
typedef struct {
  float time, value[3], in[3], out[3];
  int32_t mode;
  float in_weight[3], out_weight[3];
} vec_key;
_Static_assert(sizeof(quat_key) == 0x58 && sizeof(vec_key) == 0x44, "Unity's key strides");

#define BONES 64
#define RIGS 12
#define KEYS 24

static quat_key quat_keys[BONES][KEYS];
static vec_key vec_keys[BONES][KEYS];
static struct {
  int quat, vec;
} anim_cache[RIGS][BONES];
static float pose_q[RIGS][BONES][4], pose_t[RIGS][BONES][4];

static void anim_setup(void) {
  for (int b = 0; b < BONES; b++)
    for (int k = 0; k < KEYS; k++) {
      quat_key *q = &quat_keys[b][k];
      vec_key *v = &vec_keys[b][k];
      q->time = v->time = (float)k * 0.125f;
      quat_random(q->value);
      for (int i = 0; i < 4; i++) q->in[i] = rndf(), q->out[i] = rndf();
      for (int i = 0; i < 3; i++) v->value[i] = rndf() * 4, v->in[i] = rndf(), v->out[i] = rndf();
    }
  memset(anim_cache, 0, sizeof anim_cache);
}

// the segment holding t: the cached one, else a binary search
#define FIND_KEY(name, type)                                                                         \
  static NOINLINE int name(const type *keys, int cached, float t) {                                  \
    if (t >= keys[cached].time && t < keys[cached + 1].time) return cached;                          \
    int lo = 0, hi = KEYS - 1;                                                                       \
    while (hi - lo > 1) {                                                                            \
      int mid = (lo + hi) / 2;                                                                       \
      if (keys[mid].time <= t) lo = mid;                                                             \
      else hi = mid;                                                                                 \
    }                                                                                                \
    return lo;                                                                                       \
  }
FIND_KEY(find_quat, quat_key)
FIND_KEY(find_vec, vec_key)

static inline v4 hermite(v4 p0, v4 m0, v4 m1, v4 p1, float u, float dt) {
  float u2 = u * u, u3 = u2 * u;
  v4 r = v4_mul(p0, v4_all(2 * u3 - 3 * u2 + 1));
  r = v4_mla(r, m0, v4_all((u3 - 2 * u2 + u) * dt));
  r = v4_mla(r, m1, v4_all((u3 - u2) * dt));
  return v4_mla(r, p1, v4_all(3 * u2 - 2 * u3));
}

static NOINLINE void eval_quat(const quat_key *keys, int *cache, float t, float *out) {
  int k = *cache = find_quat(keys, *cache, t);
  const quat_key *a = &keys[k], *b = a + 1;
  float dt = b->time - a->time;
  v4 q = hermite(v4_load(a->value), v4_load(a->out), v4_load(b->in), v4_load(b->value), (t - a->time) / dt, dt);
  v4 sq = v4_mul(q, q);
  float n = v4_at(sq, 0) + v4_at(sq, 1) + v4_at(sq, 2) + v4_at(sq, 3);
  v4_store(out, n > 1e-6f ? v4_mul(q, v4_all(1.0f / __builtin_sqrtf(n))) : v4_load(a->value));
}

static NOINLINE void eval_vec(const vec_key *keys, int *cache, float t, float *out) {
  int k = *cache = find_vec(keys, *cache, t);
  const vec_key *a = &keys[k], *b = a + 1;
  float dt = b->time - a->time;
  // 16-byte loads of 3-float fields: the 4th lane is the next field, dropped below
  v4_store(out, hermite(v4_load(a->value), v4_load(a->out), v4_load(b->in), v4_load(b->value), (t - a->time) / dt, dt));
  out[3] = 1;
}

static void anim_frame(unsigned frame) {
  for (int r = 0; r < RIGS; r++) {
    // 1/60 s steps, each rig at its own phase; wrapped below the last key
    unsigned step = (frame * 2 + (unsigned)r * 31) % 340;
    float t = (float)step / 120.0f;
    for (int b = 0; b < BONES; b++) {
      eval_quat(quat_keys[b], &anim_cache[r][b].quat, t, pose_q[r][b]);
      eval_vec(vec_keys[b], &anim_cache[r][b].vec, t, pose_t[r][b]);
    }
  }
}

static uint32_t anim_sum(uint32_t h) { return mix(mix(h, pose_q, sizeof pose_q), pose_t, sizeof pose_t); }

// ---- skin: 4-bone skinning into tightly packed vertices (12- and 20-byte strides), each position one 16-byte store: every other one lands on 4 mod 8

#define SKIN_VERTS WL_SKIN_VERTS

typedef struct {
  float pos[4], uv[2], weight[4];
  uint8_t bone[4];
} skin_vert;

static skin_vert skin_in[SKIN_VERTS];
static m4 skin_bones[BONES];
// + 4: the last position's store runs one float past it
static float skin_out12[SKIN_VERTS * 3 + 4], skin_out20[SKIN_VERTS * 5 + 4];

static void skin_setup(void) {
  for (int i = 0; i < SKIN_VERTS; i++) {
    skin_vert *v = &skin_in[i];
    for (int k = 0; k < 3; k++) v->pos[k] = rndf();
    v->pos[3] = 1;
    v->uv[0] = rndf();
    v->uv[1] = rndf();
    for (int k = 0; k < 4; k++) v->weight[k] = 0.25f + rndf() * 0.125f, v->bone[k] = (uint8_t)(rnd() % BONES);
  }
}

static inline v4 skin_one(const skin_vert *v) {
  v4 r = v4_all(0);
  for (int k = 0; k < 4; k++) {
    const m4 *m = &skin_bones[v->bone[k]];
    v4 p = v4_mla(m->c[3], m->c[0], v4_all(v->pos[0]));
    p = v4_mla(p, m->c[1], v4_all(v->pos[1]));
    p = v4_mla(p, m->c[2], v4_all(v->pos[2]));
    r = v4_mla(r, p, v4_all(v->weight[k]));
  }
  return r;
}

static NOINLINE void skin12(float *out) {
  for (int i = 0; i < SKIN_VERTS; i++) v4_store(out + i * 3, skin_one(&skin_in[i]));
}

static NOINLINE void skin20(float *out) {
  for (int i = 0; i < SKIN_VERTS; i++) {
    float *o = out + i * 5;
    v4_store(o, skin_one(&skin_in[i]));
    memcpy(o + 3, skin_in[i].uv, 8);
  }
}

void wl_skin_pose(unsigned frame) {
  float t[3] = {(float)(frame % 64) / 16.0f, 1, 2};
  for (int b = 0; b < BONES; b++) m4_from_trs(&skin_bones[b], quat_keys[b][frame % KEYS].value, t, 1.5f);
}

void wl_skin(float *out12, float *out20) {
  skin12(out12);
  skin20(out20);
}

static void skin_frame(unsigned frame) {
  wl_skin_pose(frame);
  wl_skin(skin_out12, skin_out20);
}

static uint32_t skin_sum(uint32_t h) { return mix(mix(h, skin_out12, sizeof skin_out12), skin_out20, sizeof skin_out20); }

// ---- cull: a transform hierarchy, world bounds, six frustum planes

#define NODES WL_NODES

static struct {
  float q[4], t[4], center[4], extent[4];
  int parent;
} nodes[NODES];
static m4 world[NODES];
static uint32_t visible[NODES + 1];

static void cull_setup(void) {
  for (int i = 0; i < NODES; i++) {
    quat_random(nodes[i].q);
    for (int k = 0; k < 3; k++) {
      nodes[i].t[k] = rndf() * 3;
      nodes[i].center[k] = rndf();
      nodes[i].extent[k] = 0.5f + rndf() * 0.25f;
    }
    nodes[i].parent = i ? (int)(rnd() % (uint32_t)i) : -1;
  }
}

static inline float absf(float x) { return x < 0 ? -x : x; }

static NOINLINE int inside(const m4 *m, const float *center, const float *extent, float planes[6][4]) {
  float c[4], a[4][4];
  v4 p = v4_mla(m->c[3], m->c[0], v4_all(center[0]));
  p = v4_mla(p, m->c[1], v4_all(center[1]));
  v4_store(c, v4_mla(p, m->c[2], v4_all(center[2])));
  for (int k = 0; k < 3; k++) v4_store(a[k], m->c[k]);
  for (int i = 0; i < 6; i++) {
    const float *n = planes[i];
    float d = n[0] * c[0] + n[1] * c[1] + n[2] * c[2] + n[3], r = 0;
    for (int k = 0; k < 3; k++) r += extent[k] * absf(n[0] * a[k][0] + n[1] * a[k][1] + n[2] * a[k][2]);
    if (d < -r) return 0;
  }
  return 1;
}

static void cull_frame(unsigned frame) {
  float shift = (float)(frame % 32) / 8.0f;
  float planes[6][4] = {{1, 0, 0, 4 + shift}, {-1, 0, 0, 4}, {0, 1, 0, 4}, {0, -1, 0, 4 + shift}, {0, 0, 1, 4}, {0, 0, -1, 4}};
  uint32_t n = 0;
  for (int i = 0; i < NODES; i++) {
    m4 local;
    m4_from_trs(&local, nodes[i].q, nodes[i].t, 1);
    if (nodes[i].parent < 0) world[i] = local;
    else m4_mul(&world[i], &world[nodes[i].parent], &local);
    if (inside(&world[i], nodes[i].center, nodes[i].extent, planes)) visible[++n] = (uint32_t)i;
  }
  visible[0] = n;
  memset(&visible[n + 1], 0, (NODES - n) * sizeof visible[0]);
}

const uint32_t *wl_visible(void) { return visible; }
void wl_node_position(uint32_t node, float out[4]) { v4_store(out, world[node].c[3]); }

static uint32_t cull_sum(uint32_t h) { return mix(mix(h, world, sizeof world), visible, sizeof visible); }

// ---- calls: many small functions, direct, through pointers, and their returns

#define OBJECTS 512
#define CALL_ROUNDS 288

typedef struct object object;
typedef uint32_t (*method)(object *self, uint32_t arg);
struct object {
  const method *methods;
  uint32_t id, generation, state;
  object *next;
};
static object objects[OBJECTS];

static NOINLINE int handle_ok(uint32_t handle) {
  uint32_t i = handle & 0xffff;
  return i < OBJECTS && objects[i].generation == handle >> 16;
}
static NOINLINE object *resolve(uint32_t handle) { return handle_ok(handle) ? &objects[handle & 0xffff] : NULL; }
static NOINLINE uint32_t get_state(const object *o) { return o->state; }
static NOINLINE void set_state(object *o, uint32_t v) { o->state = v; }

static uint32_t m_add(object *o, uint32_t a) {
  set_state(o, get_state(o) + a);
  return get_state(o);
}
static uint32_t m_xor(object *o, uint32_t a) {
  set_state(o, get_state(o) ^ (a << 3));
  return o->id;
}
static uint32_t m_forward(object *o, uint32_t a) { return o->next->methods[(a >> 4) & 1](o->next, a + 1); }
static uint32_t m_count(object *o, uint32_t a) { return a & 1 ? o->state + 1 : o->state >> 1; }
static const method methods_a[4] = {m_add, m_xor, m_forward, m_count};
static const method methods_b[4] = {m_xor, m_count, m_add, m_forward};

static void calls_setup(void) {
  for (uint32_t i = 0; i < OBJECTS; i++)
    objects[i] = (object){rnd() & 1 ? methods_a : methods_b, i, rnd() & 0xffff, rnd(), &objects[rnd() % OBJECTS]};
  // methods 2 of a, 3 of b forward to method 0 / 1, which never forward: no unbounded chain
}

static void calls_frame(unsigned frame) {
  uint32_t acc = frame;
  for (int r = 0; r < CALL_ROUNDS; r++)
    for (uint32_t i = 0; i < OBJECTS; i++) {
      object *o = resolve(objects[i].generation << 16 | i);
      if (o) acc += o->methods[(acc ^ i) & 3](o, acc);
    }
#ifdef WL_BREAK
  // the gate's deliberate break: this side alone computes another result
  acc ^= 1;
#endif
  objects[frame % OBJECTS].state ^= acc;
}

static uint32_t calls_sum(uint32_t h) {
  for (uint32_t i = 0; i < OBJECTS; i++) h = mix(h, &objects[i].state, 4);
  return h;
}

// ---- jobs: three workers fed through a lock-free stack (pointer + counter swapped as 16 bytes), futex waits on both sides
// arm64: ldxp/stxp, as Unity. rv64gc has no 16-byte atomic: the compiler's library call takes a lock, so this row's native side is another algorithm there.

#define WORKERS 3
#define JOBS 72
#define JOB_FLOATS 256

typedef struct job {
  struct job *next;
  uint32_t index, frame;
} job;
typedef union {
  struct {
    job *top;
    uint64_t count;
  };
  unsigned __int128 both;
} __attribute__((aligned(16))) stack_head;

static struct {
  stack_head ready, free;
  _Atomic uint32_t work, done, pending, stop;
} js __attribute__((aligned(64)));
static job job_nodes[JOBS];
static float job_out[JOBS][JOB_FLOATS];
static pthread_t job_threads[WORKERS];
static _Atomic uint64_t job_cpu_ns;

static uint64_t now_ns(clockid_t c) {
  struct timespec t;
  clock_gettime(c, &t);
  return (uint64_t)t.tv_sec * 1000000000u + (uint64_t)t.tv_nsec;
}

static void futex_wait(_Atomic uint32_t *at, uint32_t seen) { syscall(SYS_futex, at, FUTEX_WAIT_PRIVATE, seen, NULL, NULL, 0); }
static void futex_wake(_Atomic uint32_t *at, int n) { syscall(SYS_futex, at, FUTEX_WAKE_PRIVATE, n, NULL, NULL, 0); }

// rv64gc: the library call named above is meant
#pragma clang diagnostic ignored "-Watomic-alignment"
static NOINLINE void push(stack_head *s, job *j) {
  stack_head old = {.both = __atomic_load_n(&s->both, __ATOMIC_ACQUIRE)}, new;
  do {
    __atomic_store_n(&j->next, old.top, __ATOMIC_RELAXED);
    new.top = j;
    new.count = old.count + 1;
  } while (!__atomic_compare_exchange_n(&s->both, &old.both, new.both, 0, __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE));
}

// nodes are static, so reading `next` of a node another thread just took is safe; the counter then fails the swap
static NOINLINE job *pop(stack_head *s) {
  stack_head old = {.both = __atomic_load_n(&s->both, __ATOMIC_ACQUIRE)}, new;
  do {
    if (!old.top) return NULL;
    new.top = __atomic_load_n(&old.top->next, __ATOMIC_RELAXED);
    new.count = old.count + 1;
  } while (!__atomic_compare_exchange_n(&s->both, &old.both, new.both, 0, __ATOMIC_ACQ_REL, __ATOMIC_ACQUIRE));
  return old.top;
}

static NOINLINE void job_run(const job *j) {
  float *out = job_out[j->index], x = (float)(j->index + 1) / 64.0f, step = (float)(j->frame % 16 + 1) / 1024.0f;
  for (int i = 0; i < JOB_FLOATS; i++) {
    out[i] = (x * x + 1.0f) / (x + 2.0f);
    x += step;
  }
}

static void *worker(void *arg) {
  (void)arg;
  uint64_t cpu = now_ns(CLOCK_THREAD_CPUTIME_ID);
  for (;;) {
    uint32_t seen = atomic_load(&js.work);
    job *j;
    while ((j = pop(&js.ready))) {
      job_run(j);
      push(&js.free, j);
      // published before the frame can end, so the main thread reads it complete
      if (atomic_load(&js.pending) <= WORKERS) {
        uint64_t t = now_ns(CLOCK_THREAD_CPUTIME_ID);
        atomic_fetch_add(&job_cpu_ns, t - cpu);
        cpu = t;
      }
      if (atomic_fetch_sub(&js.pending, 1) == 1) {
        atomic_fetch_add(&js.done, 1);
        futex_wake(&js.done, 1);
      }
    }
    if (atomic_load(&js.stop)) return NULL;
    futex_wait(&js.work, seen);
  }
}

static void jobs_setup(void) {
  memset(&js, 0, sizeof js);
  for (int i = 0; i < JOBS; i++) push(&js.free, &job_nodes[i]);
  for (int i = 0; i < WORKERS; i++)
    if (pthread_create(&job_threads[i], NULL, worker, NULL)) abort();
}

static void jobs_frame(unsigned frame) {
  uint32_t seen = atomic_load(&js.done);
  atomic_store(&js.pending, JOBS);
  for (uint32_t i = 0; i < JOBS; i++) {
    job *j = pop(&js.free);
    // every node came back: a frame ends only after its last push
    if (!j) abort();
    j->index = i;
    j->frame = frame;
    push(&js.ready, j);
    if (i % 8 == 0) {
      atomic_fetch_add(&js.work, 1);
      futex_wake(&js.work, 1);
    }
  }
  atomic_fetch_add(&js.work, 1);
  futex_wake(&js.work, WORKERS);
  while (atomic_load(&js.done) == seen) futex_wait(&js.done, seen);
}

static uint32_t jobs_sum(uint32_t h) { return mix(h, job_out, sizeof job_out); }

static void jobs_end(void) {
  atomic_store(&js.stop, 1);
  atomic_fetch_add(&js.work, 1);
  futex_wake(&js.work, WORKERS);
  for (int i = 0; i < WORKERS; i++) pthread_join(job_threads[i], NULL);
}

// ---- the run

const wl_workload wl_cpu[WL_CPU_COUNT] = {
    [WL_ANIM] = {"anim", anim_setup, anim_frame, anim_sum, NULL, NULL},
    [WL_SKIN] = {"skin", skin_setup, skin_frame, skin_sum, NULL, NULL},
    [WL_CULL] = {"cull", cull_setup, cull_frame, cull_sum, NULL, NULL},
    [WL_CALLS] = {"calls", calls_setup, calls_frame, calls_sum, NULL, NULL},
    [WL_JOBS] = {"jobs", jobs_setup, jobs_frame, jobs_sum, jobs_end, NULL},
};

static int by_value(const void *a, const void *b) {
  uint64_t x = *(const uint64_t *)a, y = *(const uint64_t *)b;
  return (x > y) - (x < y);
}

static uint64_t gl_cpu_ns, gl_from;

void wl_gl_begin(void) { gl_from = now_ns(CLOCK_THREAD_CPUTIME_ID); }
void wl_gl_end(void) { gl_cpu_ns += now_ns(CLOCK_THREAD_CPUTIME_ID) - gl_from; }

void wl_run_set(const wl_workload *set, size_t count, unsigned frames, const char *only, wl_line line) {
  uint64_t *walls = calloc(frames, sizeof *walls);
  if (!frames || !walls) abort();
  for (size_t w = 0; w < count; w++) {
    const wl_workload *load = &set[w];
    const wl_gpu *gpu = load->gpu;
    if (only && strcmp(only, load->name)) continue;
    // the same input whichever workloads ran before; skin poses its bones from anim's keys
    rng_state = 0x2545f491;
    if (load->setup == skin_setup) anim_setup();
    uint32_t sum = 2166136261u, image = 2166136261u;
    uint64_t cpu = 0, wall = 0, gl = 0, finish = 0;
    load->setup();
    for (unsigned f = 0; f < WL_WARM + frames; f++) {
      atomic_store(&job_cpu_ns, 0);
      gl_cpu_ns = 0;
      uint64_t w0 = now_ns(CLOCK_MONOTONIC), c0 = now_ns(CLOCK_THREAD_CPUTIME_ID);
      load->frame(f);
      uint64_t c1 = now_ns(CLOCK_THREAD_CPUTIME_ID), w1 = now_ns(CLOCK_MONOTONIC), w2 = w1;
      if (gpu) {
        gpu->finish();
        w2 = now_ns(CLOCK_MONOTONIC);
        image = gpu->image(image);
      }
      sum = load->sum(sum);
      if (gpu) gpu->present(w2 - w0);
      if (f < WL_WARM) continue;
      cpu += c1 - c0 + atomic_load(&job_cpu_ns);
      wall += walls[f - WL_WARM] = w1 - w0;
      gl += gl_cpu_ns;
      finish += w2 - w1;
    }
    if (load->end) load->end();
    qsort(walls, frames, sizeof *walls, by_value);
    char text[320];
    int n = snprintf(text, sizeof text, "workload %s abi=%s build=%s frames=%u cpu_us=%.1f wall_us=%.1f wall_p50_us=%.1f sum=%08x", load->name, WL_ABI, WL_BUILD, frames,
                     (double)cpu / 1e3 / frames, (double)wall / 1e3 / frames, (double)walls[frames / 2] / 1e3, sum);
    if (gpu) snprintf(text + n, sizeof text - (size_t)n, " gl_cpu_us=%.1f gpu_us=%.1f img=%08x", (double)gl / 1e3 / frames, (double)finish / 1e3 / frames, image);
    line(text);
  }
  free(walls);
}

void wl_run(unsigned frames, const char *only, wl_line line) { wl_run_set(wl_cpu, WL_CPU_COUNT, frames, only, line); }
