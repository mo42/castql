// castql runtime: support code for every generated program.
//
// Templates and small hot functions are defined here, so they inline into
// the generated code; everything else lives in castql_runtime.cpp, which castql
// compiles once per toolchain and links into every program (unused functions
// are dropped by --gc-sections). Values are plain C++ types
// (int64_t, double, std::string, bool, and the Date, Timestamp, Interval and
// Dec<S> structs below); nullable values are std::optional<T>.
// Operators are "lifted": if any argument is an empty optional, the result is
// an empty optional (SQL NULL propagation), otherwise the plain operation runs.
#ifndef CASTQL_RUNTIME_HPP
#define CASTQL_RUNTIME_HPP
#include <algorithm>
#include <bit>
#include <memory>
#include <array>
#include <atomic>
#include <thread>
#include <compare>
#include <cctype>
#include <charconv>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <limits>
#include <optional>
#include <string>
#include <string_view>
#include <tuple>
#include <type_traits>
#include <unordered_map>
#include <unordered_set>
#include <utility>
#include <vector>

namespace castql {

[[noreturn]] void fail(const std::string& msg);

// ----------------------------------------------------------------- threads
//
// A pipeline reading a file runs on several threads: thread t reads the
// t-th contiguous part of the file into its own state (hash tables, sort
// buffers, output), and the states are merged in thread order, so results
// are the same as reading sequentially.

// Threads to use: $CASTQL_THREADS, or the hardware's.
size_t threads();
// Records the program's arguments (for retry_sequential).
void set_args(int argc, char** argv);
// Before reading PostgreSQL: makes room for libpq (see the definition).
void reserve_static_tls();

// The tables of a query's script (CREATE TABLE, INSERT, ...; see dml.rs in
// castql). Each statement writes the table's new version to a staging file
// next to it; commit() moves the last versions into place and removes
// dropped tables, so a script that fails changes no file.
class Script {
public:
  // Per table: its file and its name (in messages).
  explicit Script(std::vector<std::pair<std::string, std::string>> tables);
  ~Script();
  // CREATE TABLE: whether to write it (false: IF NOT EXISTS and it exists).
  bool create(size_t t, bool replace, bool if_not_exists);
  // INSERT, UPDATE, DELETE: the table must exist.
  void need(size_t t);
  // The staging file statement `step` writes table t's new version to.
  const char* stage(size_t t, size_t step);
  // The staging file holds the table now.
  void staged(size_t t);
  void drop(size_t t, bool if_exists);
  void commit();
  // On failure: removes the staging files (the tables stay as they were).
  void abandon();
  // The file holding table t now.
  const char* path(size_t t) const;

private:
  struct Table {
    std::string path, name, cur, pending;
    bool exists, existed;
    std::vector<std::string> staged;
  };
  std::vector<Table> t_;
};
// The file holding table t of the running script now.
const char* table_path(size_t t);
// Set on a thread reading a CSV part whose start was found by counting
// quotes: if quotes are not balanced (a stray quote inside an unquoted
// field), the start may be wrong, and so may any error the thread hits.
// fail() then calls retry_sequential instead of reporting it.
struct Speculative {
  static thread_local bool on;
  bool was;
  explicit Speculative(bool s) : was(on) { on = on || s; }
  ~Speculative() { on = was; }
  Speculative(const Speculative&) = delete;
  Speculative& operator=(const Speculative&) = delete;
};
// Runs the program again on one thread (a parallel CSV read went wrong);
// fails with `why` if it already runs on one.
[[noreturn]] void retry_sequential(const std::string& why);
// Smallest file part worth a thread: $CASTQL_MIN_PART_BYTES, or 1 MiB.
size_t min_part_bytes();

// Threads worth using for `n` items of `bytes` each.
inline size_t threads_for(size_t n, size_t bytes) {
  return std::max<size_t>(1, std::min(threads(), n * bytes / min_part_bytes()));
}

// Runs f(i) for i in [0, n) on up to `t` threads, handing out indices in
// order (for independent work items of uneven size).
template <class F> void parallel_for(size_t n, size_t t, F&& f) {
  t = std::min(t, n);
  if (t <= 1) {
    for (size_t i = 0; i < n; ++i)
      f(i);
    return;
  }
  std::atomic<size_t> next{0};
  parallel(t, [&](size_t) {
    for (size_t i; (i = next.fetch_add(1, std::memory_order_relaxed)) < n;)
      f(i);
  });
}

// Stable merge of [a, a + na) and [b, b + nb) (moved from) into out, on
// `parts` threads: each writes a slice of the output, found by binary
// search on its diagonal (merge path). Equal elements: a's first.
template <class It, class Less>
void parallel_merge(It a, size_t na, It b, size_t nb, It out, Less& less, size_t parts) {
  size_t n = na + nb;
  parts = std::max<size_t>(1, std::min(parts, n / 4096));
  auto split = [&](size_t d) {
    size_t lo = d > nb ? d - nb : 0, hi = std::min(d, na);
    while (lo < hi) {
      size_t mid = lo + (hi - lo) / 2;
      if (!less(b[d - mid - 1], a[mid]))
        lo = mid + 1;
      else
        hi = mid;
    }
    return lo;
  };
  // All split points first: merging moves elements other searches read.
  std::vector<size_t> d(parts + 1), i(parts + 1);
  for (size_t p = 0; p <= parts; ++p) {
    d[p] = n * p / parts;
    i[p] = split(d[p]);
  }
  parallel(parts, [&](size_t p) {
    std::merge(std::make_move_iterator(a + i[p]), std::make_move_iterator(a + i[p + 1]),
               std::make_move_iterator(b + (d[p] - i[p])), std::make_move_iterator(b + (d[p + 1] - i[p + 1])),
               out + d[p], less);
  });
}

// Sorts [first, last) on `t` threads: runs sorted by run_sort(first, last),
// then rounds of parallel merges (stable if run_sort is).
template <class T, class Less, class RunSort>
void parallel_sort_runs(T* first, T* last, Less& less, size_t t, RunSort run_sort) {
  size_t n = size_t(last - first);
  if (t <= 1 || n < 8192) {
    run_sort(first, last);
    return;
  }
  std::vector<size_t> b(t + 1);
  for (size_t i = 0; i <= t; ++i)
    b[i] = n * i / t;
  parallel(t, [&](size_t i) { run_sort(first + b[i], first + b[i + 1]); });
  std::vector<T> tmp(n);
  T* src = first;
  T* dst = tmp.data();
  while (b.size() > 2) {
    std::vector<size_t> nb{0};
    for (size_t i = 0; i + 1 < b.size(); i += 2) {
      if (i + 2 < b.size()) {
        parallel_merge(src + b[i], b[i + 1] - b[i], src + b[i + 1], b[i + 2] - b[i + 1], dst + b[i], less, t);
        nb.push_back(b[i + 2]);
      } else {
        std::move(src + b[i], src + b[i + 1], dst + b[i]);
        nb.push_back(b[i + 1]);
      }
    }
    b.swap(nb);
    std::swap(src, dst);
  }
  if (src != first)
    std::move(src, src + n, first);
}

// std::stable_sort of [first, last) on `t` threads.
template <class T, class Less> void parallel_stable_sort(T* first, T* last, Less less, size_t t) {
  parallel_sort_runs(first, last, less, t, [&](T* a, T* b) { std::stable_sort(a, b, less); });
}
template <class T, class Less> void parallel_stable_sort(std::vector<T>& v, Less less) {
  parallel_stable_sort(v.data(), v.data() + v.size(), less, threads_for(v.size(), sizeof(T)));
}

// Per-thread state lives in a vector indexed by thread; these keep each
// thread's part on its own cache lines (a row counter or a vector's end
// pointer written for every row would otherwise bounce between cores).
template <class T> struct alignas(128) Local : std::vector<T> {
  using std::vector<T>::vector;
};
struct alignas(128) Counter {
  size_t n = 0;
};

// Appends parts 1.. of per-thread row buffers to part 0, in order.
template <class T> void concat_parts(std::vector<Local<T>>& parts) {
  size_t n = 0;
  for (const auto& p : parts)
    n += p.size();
  auto& d = parts[0];
  d.reserve(n);
  for (size_t t = 1; t < parts.size(); ++t) {
    d.insert(d.end(), std::make_move_iterator(parts[t].begin()), std::make_move_iterator(parts[t].end()));
    std::vector<T>().swap(parts[t]);
  }
}
// Runs f(ctx, 0) ... f(ctx, n - 1) in parallel (f(ctx, 0) on the calling
// thread).
void parallel_run(size_t n, void (*f)(void* ctx, size_t t), void* ctx);
// Runs f(0) ... f(n - 1) in parallel (f(0) on the calling thread). f is
// called through a pointer, once per thread, so that the code starting
// threads is compiled once, in the runtime, and not for every f.
template <class F> void parallel(size_t n, F&& f) {
  parallel_run(
      n, [](void* ctx, size_t t) { (*static_cast<std::remove_reference_t<F>*>(ctx))(t); },
      const_cast<void*>(static_cast<const void*>(std::addressof(f))));
}

// ---------------------------------------------------------------- nullability

template <class T> struct is_opt : std::false_type {};
template <class T> struct is_opt<std::optional<T>> : std::true_type {
  using inner = T;
};
template <class T> constexpr bool is_opt_v = is_opt<std::decay_t<T>>::value;
template <class T> struct unopt {
  using type = T;
};
template <class T> struct unopt<std::optional<T>> {
  using type = T;
};
template <class T> using unopt_t = typename unopt<std::decay_t<T>>::type;

template <class T> inline bool is_null(const T& x) {
  if constexpr (std::is_same_v<std::decay_t<T>, std::nullopt_t>)
    return true;
  else if constexpr (is_opt_v<T>)
    return !x.has_value();
  else
    return false;
}

template <class T> inline decltype(auto) val(const T& x) {
  if constexpr (is_opt_v<T>)
    return *x;
  else
    return (x);
}
// A temporary's value is moved out: a reference to it would dangle (`auto&&
// c = val(f(...))`).
template <class T>
  requires(!std::is_reference_v<T>)
inline auto val(T&& x) {
  if constexpr (is_opt_v<T>)
    return std::move(*x);
  else
    return std::move(x);
}

// A value written to a NOT NULL column.
template <class R, class T, class M> inline R not_null(const T& x, const M& msg) {
  if constexpr (is_opt_v<T>) {
    if (!x)
      fail(std::string(std::string_view(msg)));
    return R(*x);
  } else {
    return R(x);
  }
}

template <class T> inline bool truthy(const T& x) {
  if constexpr (is_opt_v<T>)
    return x.has_value() && *x;
  else
    return x;
}

template <class F, class... A> inline auto lift(F f, const A&... a) {
  using R = std::decay_t<decltype(f(val(a)...))>;
  if constexpr ((is_opt_v<A> || ...) && is_opt_v<R>) {
    // f itself may return NULL: one level of optional.
    if ((is_null(a) || ...))
      return R{};
    return R{f(val(a)...)};
  } else if constexpr ((is_opt_v<A> || ...)) {
    if ((is_null(a) || ...))
      return std::optional<R>{};
    return std::optional<R>{f(val(a)...)};
  } else {
    return f(a...);
  }
}

// -------------------------------------------------------------------- integers
//
// TINYINT .. BIGINT are int8_t .. int64_t, UTINYINT .. UBIGINT uint8_t ..
// uint64_t, and HUGEINT is __int128 (which std::is_integral does not cover
// in strict C++20 mode).

template <class T>
constexpr bool is_int_v = (std::is_integral_v<std::decay_t<T>> &&
                           !std::is_same_v<std::decay_t<T>, bool>) ||
                          std::is_same_v<std::decay_t<T>, __int128>;
template <class T> constexpr bool is_signed_int_v = is_int_v<T> && (T(-1) < T(0));
template <class T> constexpr __int128 int_max() {
  if constexpr (std::is_same_v<T, __int128>)
    return __int128(~(unsigned __int128)0 >> 1);
  else
    return __int128(std::numeric_limits<T>::max());
}
template <class T> constexpr __int128 int_min() {
  if constexpr (std::is_same_v<T, __int128>)
    return -int_max<T>() - 1;
  else
    return __int128(std::numeric_limits<T>::min());
}
template <class T> constexpr bool int_fits(__int128 v) {
  return v >= int_min<T>() && v <= int_max<T>();
}
inline __int128 i128_of(int64_t hi, uint64_t lo) { return (__int128(hi) << 64) | lo; }
// The name error messages use for an integer type: INT32, UINT8, ...
template <class T> inline std::string int_label() {
  return std::string(is_signed_int_v<T> ? "INT" : "UINT") + std::to_string(sizeof(T) * 8);
}

// ------------------------------------------------------------------ conversion

std::string i128_text(__int128 v);
template <class T>
  requires(is_int_v<T>)
inline std::string to_text(T v) {
  if constexpr (sizeof(T) > 8) {
    return i128_text(v);
  } else {
    char buf[24];
    auto r = std::to_chars(buf, buf + sizeof buf, v);
    return std::string(buf, r.ptr);
  }
}
// Formats a double: shortest round-trip form, "100.0" not "100".
size_t format_double(double v, char* buf, size_t cap);
std::string to_text(double v);
inline std::string to_text(bool v) { return v ? "true" : "false"; }
inline std::string to_text(std::string_view v) { return std::string(v); }

// ------------------------------------------------------- dates and decimals
//
// DATE: days since 1970-01-01. TIMESTAMP: microseconds since 1970-01-01.
// INTERVAL: (months, days, micros), compared after normalizing 30 days to
// a month and 24 hours to a day. DECIMAL(w, s): Dec<s>, a
// 128-bit integer scaled by 10^s (the width only matters at compile time
// and in casts).

constexpr int64_t MICROS_PER_SEC = 1000000;
constexpr int64_t MICROS_PER_DAY = 86400 * MICROS_PER_SEC;

struct Date {
  int32_t days = 0;
  auto operator<=>(const Date&) const = default;
};
struct Timestamp {
  int64_t micros = 0;
  Timestamp() = default;
  constexpr explicit Timestamp(int64_t us) : micros(us) {}
  constexpr explicit Timestamp(Date d) : micros(int64_t(d.days) * MICROS_PER_DAY) {}
  auto operator<=>(const Timestamp&) const = default;
};
// TIMESTAMP WITH TIME ZONE: microseconds since 1970-01-01 00:00:00 UTC;
// shown, and taken apart, in the session time zone (`TZ`, else
// /etc/localtime).
struct TimestampTz {
  int64_t micros = 0;
  TimestampTz() = default;
  constexpr explicit TimestampTz(int64_t us) : micros(us) {}
  auto operator<=>(const TimestampTz&) const = default;
};
// A time zone (from the tz database).
struct Zone;
const Zone& local_zone();
// The zone of a tz database name; nullptr if there is none.
const Zone* find_zone(std::string_view name);
const std::string& zone_name(const Zone& z);
// Seconds east of UTC at a UTC instant (in seconds).
int32_t zone_offset(const Zone& z, int64_t utc_secs);
// The UTC instant of a wall-clock time (microseconds); a skipped time
// is read with the offset before the change, a repeated one as its later
// instance (as ICU does).
int64_t zone_utc(const Zone& z, int64_t local_micros);
// TIME: microseconds since midnight (24:00:00 is valid).
struct Time {
  int64_t micros = 0;
  auto operator<=>(const Time&) const = default;
};
// TIME WITH TIME ZONE: a time of day and its UTC offset (seconds, east
// positive). Ordered by the UTC time (not wrapped to a day),
// then larger offsets first; equal only with equal offsets.
struct TimeTz {
  int64_t micros = 0;
  int32_t offset = 0;
  TimeTz() = default;
  constexpr TimeTz(int64_t us, int32_t off) : micros(us), offset(off) {}
  constexpr int64_t utc() const { return micros - int64_t(offset) * 1000000; }
  bool operator==(const TimeTz&) const = default;
  std::strong_ordering operator<=>(const TimeTz& o) const {
    if (auto c = utc() <=> o.utc(); c != 0)
      return c;
    return o.offset <=> offset;
  }
};
struct Interval {
  int32_t months = 0;
  int32_t days = 0;
  int64_t micros = 0;
  // (months, days, micros) with micros < 1 day and days < 30 carried up.
  std::tuple<int64_t, int64_t, int64_t> norm() const {
    int64_t us = micros % MICROS_PER_DAY;
    int64_t d = int64_t(days) + micros / MICROS_PER_DAY;
    int64_t m = int64_t(months) + d / 30;
    return {m, d % 30, us};
  }
  bool operator==(const Interval& o) const { return norm() == o.norm(); }
  auto operator<=>(const Interval& o) const { return norm() <=> o.norm(); }
};

inline int64_t floordiv(int64_t a, int64_t b) {
  int64_t q = a / b;
  return (a % b != 0 && ((a < 0) != (b < 0))) ? q - 1 : q;
}

// Proleptic Gregorian calendar (H. Hinnant's algorithms).
inline int64_t days_from_civil(int64_t y, int64_t m, int64_t d) {
  y -= m <= 2;
  int64_t era = (y >= 0 ? y : y - 399) / 400;
  int64_t yoe = y - era * 400;
  int64_t doy = (153 * (m + (m > 2 ? -3 : 9)) + 2) / 5 + d - 1;
  int64_t doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
  return era * 146097 + doe - 719468;
}
struct Civil {
  int64_t y, m, d;
};
inline Civil civil_from_days(int64_t z) {
  z += 719468;
  int64_t era = (z >= 0 ? z : z - 146096) / 146097;
  int64_t doe = z - era * 146097;
  int64_t yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
  int64_t y = yoe + era * 400;
  int64_t doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
  int64_t mp = (5 * doy + 2) / 153;
  int64_t d = doy - (153 * mp + 2) / 5 + 1;
  int64_t m = mp < 10 ? mp + 3 : mp - 9;
  return {y + (m <= 2), m, d};
}
inline bool is_leap(int64_t y) { return (y % 4 == 0 && y % 100 != 0) || y % 400 == 0; }
inline int64_t days_in_month(int64_t y, int64_t m) {
  static const int8_t n[] = {31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31};
  return m == 2 && is_leap(y) ? 29 : n[m - 1];
}
Date make_date_checked(int64_t y, int64_t m, int64_t d);
inline int64_t ts_days(Timestamp t) { return floordiv(t.micros, MICROS_PER_DAY); }
inline int64_t ts_time(Timestamp t) { return t.micros - ts_days(t) * MICROS_PER_DAY; }

// Adds months, clamping the day to the end of the month (Jan 31 + 1 month
// is Feb 29 in a leap year).
inline int64_t add_months(int64_t days, int64_t months) {
  if (!months)
    return days;
  Civil c = civil_from_days(days);
  int64_t t = c.y * 12 + (c.m - 1) + months;
  int64_t y = floordiv(t, 12), m = t - y * 12 + 1;
  return days_from_civil(y, m, std::min(c.d, days_in_month(y, m)));
}

inline Timestamp operator+(Timestamp t, const Interval& i) {
  int64_t d = add_months(ts_days(t), i.months) + i.days;
  int64_t r;
  if (__builtin_mul_overflow(d, MICROS_PER_DAY, &r) ||
      __builtin_add_overflow(r, ts_time(t), &r) || __builtin_add_overflow(r, i.micros, &r))
    fail("Out of Range Error: timestamp out of range");
  return Timestamp(r);
}
inline Interval operator-(const Interval& i) { return Interval{-i.months, -i.days, -i.micros}; }
// The direction of a range() step.
inline bool interval_positive(const Interval& i) {
  return __int128(i.months) * 30 * MICROS_PER_DAY + __int128(i.days) * MICROS_PER_DAY + i.micros > 0;
}
inline bool interval_zero(const Interval& i) { return !i.months && !i.days && !i.micros; }
inline Timestamp operator+(const Interval& i, Timestamp t) { return t + i; }
inline Timestamp operator-(Timestamp t, const Interval& i) { return t + (-i); }
inline Timestamp operator+(Date d, const Interval& i) { return Timestamp(d) + i; }
inline Timestamp operator+(const Interval& i, Date d) { return Timestamp(d) + i; }
inline Timestamp operator-(Date d, const Interval& i) { return Timestamp(d) + (-i); }
// TIME ± INTERVAL uses the interval's time part and wraps around midnight.
inline Time operator+(Time t, const Interval& i) {
  int64_t r = t.micros + i.micros % MICROS_PER_DAY;
  if (r >= MICROS_PER_DAY)
    r -= MICROS_PER_DAY;
  else if (r < 0)
    r += MICROS_PER_DAY;
  return Time{r};
}
inline Time operator+(const Interval& i, Time t) { return t + i; }
inline Time operator-(Time t, const Interval& i) { return t + (-i); }
inline Timestamp operator+(Date d, Time t) { return Timestamp(int64_t(d.days) * MICROS_PER_DAY + t.micros); }
inline Timestamp operator+(Time t, Date d) { return d + t; }
inline TimeTz operator+(TimeTz t, const Interval& i) { return TimeTz((Time{t.micros} + i).micros, t.offset); }
inline TimeTz operator+(const Interval& i, TimeTz t) { return t + i; }
inline TimeTz operator-(TimeTz t, const Interval& i) { return t + (-i); }
inline Date operator+(Date d, int64_t n) { return Date{int32_t(d.days + n)}; }
inline Date operator+(int64_t n, Date d) { return d + n; }
inline Date operator-(Date d, int64_t n) { return Date{int32_t(d.days - n)}; }
inline int64_t operator-(Date a, Date b) { return int64_t(a.days) - b.days; }
inline Interval operator-(Timestamp a, Timestamp b) {
  int64_t us = a.micros - b.micros;
  return Interval{0, int32_t(us / MICROS_PER_DAY), us % MICROS_PER_DAY};
}
inline Interval operator+(const Interval& a, const Interval& b) {
  return Interval{a.months + b.months, a.days + b.days, a.micros + b.micros};
}
// The wall-clock time of an instant in the session time zone, and back.
inline Timestamp to_local(TimestampTz t) {
  return Timestamp(t.micros + int64_t(zone_offset(local_zone(), floordiv(t.micros, MICROS_PER_SEC))) *
                                  MICROS_PER_SEC);
}
inline TimestampTz from_local(Timestamp t) { return TimestampTz(zone_utc(local_zone(), t.micros)); }
// The session time zone's UTC offset (seconds) at an instant.
inline int32_t local_offset(TimestampTz t) {
  return int32_t((to_local(t).micros - t.micros) / MICROS_PER_SEC);
}
// DATE + TIMETZ: that local time on that day.
inline TimestampTz operator+(Date d, TimeTz t) {
  return TimestampTz(int64_t(d.days) * MICROS_PER_DAY + t.utc());
}
inline TimestampTz operator+(TimeTz t, Date d) { return d + t; }
TimeTz timetz_of(TimestampTz t);
std::string to_text(TimeTz t);
bool parse_timetz(std::string_view s, TimeTz& out);
// Months and days move the wall-clock date (keeping its time of day);
// microseconds are elapsed time.
inline TimestampTz operator+(TimestampTz t, const Interval& i) {
  if (i.months || i.days)
    t = from_local(to_local(t) + Interval{i.months, i.days, 0});
  int64_t r;
  if (__builtin_add_overflow(t.micros, i.micros, &r))
    fail("Out of Range Error: timestamp with time zone out of range");
  return TimestampTz(r);
}
inline TimestampTz operator+(const Interval& i, TimestampTz t) { return t + i; }
inline TimestampTz operator-(TimestampTz t, const Interval& i) { return t + (-i); }
// Whole days on the wall clock (from b, keeping its time of day), then
// elapsed microseconds (as ICU).
Interval operator-(TimestampTz a, TimestampTz b);
std::string to_text(TimestampTz t);
bool parse_timestamptz(std::string_view s, TimestampTz& out);
// The instant the query started (now(), current_timestamp).
TimestampTz query_start();
// AT TIME ZONE: the wall-clock time of `t` in zone `z`, and the instant
// of wall-clock time `t` in `z`.
struct at_zone_f {
  Timestamp operator()(std::string_view z, TimestampTz t) const;
  TimestampTz operator()(std::string_view z, Timestamp t) const;
  // The same instant of the day in zone `z` (with its offset today).
  TimeTz operator()(std::string_view z, TimeTz t) const;
};
// current_time: the time of day in the session time zone.
struct current_time_f {
  TimeTz operator()() const { return timetz_of(query_start()); }
};
inline Interval operator-(const Interval& a, const Interval& b) { return a + (-b); }
inline Interval operator*(const Interval& a, int64_t n) {
  return Interval{int32_t(a.months * n), int32_t(a.days * n), a.micros * n};
}
inline Interval operator*(int64_t n, const Interval& a) { return a * n; }
inline Interval interval_div(const Interval& a, int64_t n) {
  if (n == 0)
    fail("Invalid Input Error: Division by zero");
  int64_t m = a.months / n, mr = a.months % n;
  int64_t dd = a.days + mr * 30;
  int64_t d = dd / n, dr = dd % n;
  return Interval{int32_t(m), int32_t(d), (a.micros + dr * MICROS_PER_DAY) / n};
}

template <int S> struct Dec;
template <class T> struct is_dec : std::false_type {};
template <int S> struct is_dec<Dec<S>> : std::true_type {};
template <class T> constexpr bool is_dec_v = is_dec<std::decay_t<T>>::value;

inline __int128 pow10_i128(int n) {
  __int128 p = 1;
  while (n-- > 0)
    p *= 10;
  return p;
}
// Rescales an unscaled value, rounding half away from zero.
inline __int128 rescale(__int128 v, int from, int to) {
  if (to >= from) {
    __int128 r;
    if (__builtin_mul_overflow(v, pow10_i128(to - from), &r))
      fail("Out of Range Error: Overflow in DECIMAL rescale");
    return r;
  }
  __int128 p = pow10_i128(from - to), q = v / p, rem = v % p;
  if ((rem < 0 ? -rem : rem) * 2 >= p)
    q += v < 0 ? -1 : 1;
  return q;
}

template <int S> struct Dec {
  static constexpr int scale = S;
  __int128 v = 0;
  Dec() = default;
  static Dec raw(__int128 x) {
    Dec d;
    d.v = x;
    return d;
  }
  static Dec raw2(int64_t hi, uint64_t lo) { return raw((__int128(hi) << 64) | lo); }
  template <class I>
    requires(is_int_v<I>)
  explicit Dec(I x) : v(rescale(__int128(x), 0, S)) {}
  template <int T> explicit Dec(const Dec<T>& o) : v(rescale(o.v, T, S)) {}
  explicit operator double() const { return double(v) / double(pow10_i128(S)); }
  auto operator<=>(const Dec&) const = default;
};
#define CASTQL_DEC_OP(op, builtin, what)                                         \
  template <int S> inline Dec<S> operator op(const Dec<S>& a, const Dec<S>& b) { \
    __int128 r;                                                                \
    if (builtin(a.v, b.v, &r))                                                 \
      fail("Out of Range Error: Overflow in " what " of DECIMAL");             \
    return Dec<S>::raw(r);                                                     \
  }
CASTQL_DEC_OP(+, __builtin_add_overflow, "addition")
CASTQL_DEC_OP(-, __builtin_sub_overflow, "subtraction")
template <int A, int B> inline Dec<A + B> operator*(const Dec<A>& a, const Dec<B>& b) {
  __int128 r;
  if (__builtin_mul_overflow(a.v, b.v, &r))
    fail("Out of Range Error: Overflow in multiplication of DECIMAL");
  return Dec<A + B>::raw(r);
}
template <int S> inline Dec<S> operator-(const Dec<S>& a) { return Dec<S>::raw(-a.v); }
template <int S> inline Dec<S> operator%(const Dec<S>& a, const Dec<S>& b) {
  if (b.v == 0)
    fail("Invalid Input Error: Division by zero");
  return Dec<S>::raw(a.v % b.v);
}
template <int S> inline bool operator<(const Dec<S>& a, int b) { return a.v < b; }

std::string dec_text(__int128 v, int scale);
template <int S> inline std::string to_text(const Dec<S>& d) { return dec_text(d.v, S); }

inline void put2(std::string& s, int64_t v) {
  s.push_back(char('0' + v / 10 % 10));
  s.push_back(char('0' + v % 10));
}
void put_date(std::string& s, int64_t days);
// HH:MM:SS[.ffffff with trailing zeros trimmed]; hours may exceed 24.
void put_time(std::string& s, int64_t us);
std::string to_text(Date d);
std::string to_text(Timestamp t);
std::string to_text(const Interval& i);

// Parsing (the same formats as the compiler, src/temporal.rs).
inline bool parse_digits(std::string_view s, int64_t& out) {
  if (s.empty() || s.size() > 9)
    return false;
  out = 0;
  for (char c : s) {
    if (c < '0' || c > '9')
      return false;
    out = out * 10 + (c - '0');
  }
  return true;
}
inline std::string_view trim_ws(std::string_view s) {
  while (!s.empty() && std::isspace((unsigned char)s.front()))
    s.remove_prefix(1);
  while (!s.empty() && std::isspace((unsigned char)s.back()))
    s.remove_suffix(1);
  return s;
}
bool parse_date(std::string_view s, Date& out);
// SS[.ffffff] as microseconds (extra fraction digits are cut off).
bool parse_seconds(std::string_view s, int64_t& out, size_t max_frac);
bool parse_timestamp(std::string_view s, Timestamp& out);
bool parse_time(std::string_view s, Time& out);
std::string to_text(Time t);
bool parse_interval(std::string_view s, Interval& out);
// A decimal text as Dec<S> (rounded half away from zero), checking width W.
bool parse_decimal(std::string_view s, int scale, __int128& out);
void check_width(__int128 v, int w, const std::string& what);

// Fields of dates and timestamps (date_part, extract, date_trunc).
enum class part {
  millennium, century, decade, year, isoyear, quarter, month, week, day, dayofweek,
  isodayofweek, dayofyear, hour, minute, second, millisecond, microsecond, epoch
};
inline int64_t weekday(int64_t days) { return ((days + 4) % 7 + 7) % 7; } // Sunday = 0
// ISO 8601 (year, week): weeks start on Monday; week 1 holds the first Thursday.
std::pair<int64_t, int64_t> iso_week(int64_t days);
inline int64_t date_part_of(part p, int64_t days, int64_t us_of_day) {
  Civil c = civil_from_days(days);
  switch (p) {
  case part::millennium: return c.y > 0 ? (c.y - 1) / 1000 + 1 : c.y / 1000 - 1;
  case part::century: return c.y > 0 ? (c.y - 1) / 100 + 1 : c.y / 100 - 1;
  case part::decade: return floordiv(c.y, 10);
  case part::year: return c.y;
  case part::isoyear: return iso_week(days).first;
  case part::quarter: return (c.m - 1) / 3 + 1;
  case part::month: return c.m;
  case part::week: return iso_week(days).second;
  case part::day: return c.d;
  case part::dayofweek: return weekday(days);
  case part::isodayofweek: return weekday(days) == 0 ? 7 : weekday(days);
  case part::dayofyear: return days - days_from_civil(c.y, 1, 1) + 1;
  case part::hour: return us_of_day / (3600 * MICROS_PER_SEC);
  case part::minute: return us_of_day / (60 * MICROS_PER_SEC) % 60;
  case part::second: return us_of_day / MICROS_PER_SEC % 60;
  case part::millisecond: return us_of_day % (60 * MICROS_PER_SEC) / 1000;
  case part::microsecond: return us_of_day % (60 * MICROS_PER_SEC);
  case part::epoch: break;
  }
  return 0;
}
struct date_part_f {
  part p;
  int64_t operator()(Date d) const { return date_part_of(p, d.days, 0); }
  int64_t operator()(Timestamp t) const { return date_part_of(p, ts_days(t), ts_time(t)); }
  int64_t operator()(Time t) const { return date_part_of(p, 0, t.micros); }
  int64_t operator()(TimeTz t) const { return date_part_of(p, 0, t.micros); }
  int64_t operator()(const Interval& i) const {
    switch (p) {
    case part::millennium: return i.months / 12000;
    case part::century: return i.months / 1200;
    case part::decade: return i.months / 120;
    case part::year: return i.months / 12;
    case part::quarter: return i.months % 12 / 3 + 1;
    case part::month: return i.months % 12;
    case part::day: return i.days;
    case part::hour: return i.micros / (3600 * MICROS_PER_SEC);
    case part::minute: return i.micros / (60 * MICROS_PER_SEC) % 60;
    case part::second: return i.micros / MICROS_PER_SEC % 60;
    case part::millisecond: return i.micros % (60 * MICROS_PER_SEC) / 1000;
    case part::microsecond: return i.micros % (60 * MICROS_PER_SEC);
    default: fail("Not implemented Error: interval part not supported");
    }
  }
};
struct epoch_f {
  double operator()(Date d) const { return double(d.days) * 86400.0; }
  double operator()(Timestamp t) const { return double(t.micros) / 1e6; }
  double operator()(Time t) const { return double(t.micros) / 1e6; }
  double operator()(TimeTz t) const { return double(t.micros) / 1e6; }
  double operator()(const Interval& i) const {
    return (double(i.months) * 30 * 86400 + double(i.days) * 86400) + double(i.micros) / 1e6;
  }
};
struct date_trunc_f {
  part p;
  Timestamp operator()(Date d) const { return (*this)(Timestamp(d)); }
  Timestamp operator()(Timestamp t) const;
};
// date_diff: the number of `p` boundaries between a and b.
struct date_diff_f {
  part p;
  int64_t operator()(Date a, Date b) const { return (*this)(Timestamp(a), Timestamp(b)); }
  int64_t operator()(Time a, Time b) const { return (*this)(Timestamp(a.micros), Timestamp(b.micros)); }
  int64_t operator()(Timestamp a, Timestamp b) const;
};
struct make_time_f {
  Time operator()(int64_t h, int64_t m, double s) const;
};
inline const char* const MONTHS[] = {"January", "February", "March",     "April",
                                     "May",     "June",     "July",      "August",
                                     "September", "October", "November", "December"};
inline const char* const DAYS[] = {"Sunday",   "Monday", "Tuesday", "Wednesday",
                                   "Thursday", "Friday", "Saturday"};
struct monthname_f {
  std::string operator()(Date d) const { return MONTHS[civil_from_days(d.days).m - 1]; }
  std::string operator()(Timestamp t) const { return (*this)(Date{int32_t(ts_days(t))}); }
};
struct dayname_f {
  std::string operator()(Date d) const { return DAYS[weekday(d.days)]; }
  std::string operator()(Timestamp t) const { return (*this)(Date{int32_t(ts_days(t))}); }
};
struct last_day_f {
  Date operator()(Date d) const {
    Civil c = civil_from_days(d.days);
    return Date{int32_t(days_from_civil(c.y, c.m, days_in_month(c.y, c.m)))};
  }
  Date operator()(Timestamp t) const { return (*this)(Date{int32_t(ts_days(t))}); }
};
struct make_date_f {
  Date operator()(int64_t y, int64_t m, int64_t d) const { return make_date_checked(y, m, d); }
};
// ---- epoch conversions and other date functions
inline int64_t epoch_mul(int64_t a, int64_t b) {
  int64_t r;
  if (__builtin_mul_overflow(a, b, &r))
    fail("Out of Range Error: epoch value out of range");
  return r;
}
struct epoch_ms_f {
  int64_t operator()(Timestamp t) const { return floordiv(t.micros, 1000); }
  Timestamp operator()(int64_t ms) const { return Timestamp(epoch_mul(ms, 1000)); }
};
struct epoch_us_f {
  int64_t operator()(Timestamp t) const { return t.micros; }
};
struct epoch_ns_f {
  int64_t operator()(Timestamp t) const { return epoch_mul(t.micros, 1000); }
};
struct nanosecond_f {
  int64_t operator()(Timestamp t) const { return ts_time(t) % (60 * MICROS_PER_SEC) * 1000; }
};
struct era_f {
  int64_t operator()(Timestamp t) const { return civil_from_days(ts_days(t)).y > 0 ? 1 : 0; }
};
// Julian day number (days since 4714-11-24 BC), with the time as a fraction.
struct julian_f {
  double operator()(Date d) const { return double(int64_t(d.days) + 2440588); }
  double operator()(Timestamp t) const {
    return double(ts_days(t) + 2440588) + double(ts_time(t)) / double(MICROS_PER_DAY);
  }
};
struct make_ts_us_f {
  Timestamp operator()(int64_t us) const { return Timestamp(us); }
};
struct make_ts_f {
  Timestamp operator()(int64_t y, int64_t m, int64_t d, int64_t h, int64_t mi, double s) const;
};
// age(a, b): a - b in years, months, days and time, as in PostgreSQL.
struct age_f {
  Interval operator()(Timestamp a, Timestamp b) const;
};
// date_sub(part, a, b): complete units from a to b.
struct date_sub_months_f {
  int64_t operator()(int64_t div, Timestamp a, Timestamp b) const;
};
struct date_sub_micros_f {
  int64_t operator()(int64_t div, Timestamp a, Timestamp b) const { return (b.micros - a.micros) / div; }
};
// time_bucket(width, t, zone), as ICU does: widths below a day
// bucket elapsed time from 2000-01-03 00:00 in the zone; days and months
// bucket the zone's wall-clock time.
struct time_bucket_zone_f {
  TimestampTz operator()(const Interval& w, TimestampTz t, std::string_view z) const;
};
struct time_bucket_f {
  Timestamp operator()(const Interval& w, Timestamp t) const;
  Timestamp operator()(const Interval& w, Timestamp t, const Interval& offset) const;
  Timestamp operator()(const Interval& w, Timestamp t, Timestamp origin) const;
};
// The zone a strptime format's %z (offset, seconds east) or %Z (name) read.
struct StrpZone {
  bool has_off = false;
  int64_t off = 0;
  std::string name;
};
bool strptime_parse(std::string_view s, std::string_view f, Timestamp& out, StrpZone* zone = nullptr);
// strptime with %z / %Z: TIMESTAMP WITH TIME ZONE.
bool strptime_tz(std::string_view s, std::string_view f, TimestampTz& out);
struct strptime_tz_f {
  TimestampTz operator()(std::string_view s, std::string_view f) const {
    TimestampTz t;
    if (!strptime_tz(s, f, t))
      fail("Invalid Input Error: Could not parse string \"" + std::string(s) +
           "\" according to format specifier \"" + std::string(f) + "\"");
    return t;
  }
};
template <class R, class S, class F> R try_strptime_tz(const S& s, const F& f) {
  if (is_null(s) || is_null(f))
    return R{};
  TimestampTz t;
  if (!strptime_tz(val(s), val(f), t))
    return R{};
  return R(t);
}
struct now_f {
  TimestampTz operator()() const { return query_start(); }
};
// The UTC wall-clock time of an instant, and back (time_bucket and the
// epoch functions work on UTC).
struct tstz_utc_f {
  Timestamp operator()(TimestampTz t) const { return Timestamp(t.micros); }
};
struct utc_tstz_f {
  TimestampTz operator()(Timestamp t) const { return TimestampTz(t.micros); }
};
// date_part 'timezone' (0, seconds), 'timezone_hour' (1), 'timezone_minute' (2).
struct tz_part_f {
  int64_t operator()(int64_t which, TimestampTz t) const {
    int64_t off = zone_offset(local_zone(), floordiv(t.micros, MICROS_PER_SEC));
    return which == 0 ? off : which == 1 ? off / 3600 : off / 60 % 60;
  }
  int64_t operator()(int64_t which, TimeTz t) const {
    int64_t off = t.offset;
    return which == 0 ? off : which == 1 ? off / 3600 : off / 60 % 60;
  }
};
// to_timestamp(seconds since the epoch).
struct to_timestamp_f {
  TimestampTz operator()(double s) const {
    double us = std::nearbyint(s * 1e6);
    if (!(us > -9.2e18 && us < 9.2e18))
      fail("Out of Range Error: epoch seconds out of range");
    return TimestampTz(int64_t(us));
  }
};
struct strptime_f {
  Timestamp operator()(std::string_view s, std::string_view f) const {
    Timestamp t;
    if (!strptime_parse(s, f, t))
      fail("Invalid Input Error: Could not parse string \"" + std::string(s) +
           "\" according to format specifier \"" + std::string(f) + "\"");
    return t;
  }
};
template <class R, class S, class F> R try_strptime(const S& s, const F& f) {
  if (is_null(s) || is_null(f))
    return R{};
  Timestamp t;
  if (!strptime_parse(val(s), val(f), t))
    return R{};
  return R(t);
}
struct today_f {
  Date operator()() const;
};

struct strftime_f {
  std::string operator()(Date d, std::string_view f) const { return (*this)(Timestamp(d), f); }
  std::string operator()(std::string_view f, Date d) const { return (*this)(Timestamp(d), f); }
  std::string operator()(std::string_view f, Timestamp t) const { return (*this)(t, f); }
  std::string operator()(Timestamp t, std::string_view f) const;
  std::string operator()(std::string_view f, TimestampTz t) const { return (*this)(t, f); }
  std::string operator()(TimestampTz t, std::string_view f) const;
};

} // namespace castql (temporarily closed for the std::hash specializations)
template <> struct std::hash<castql::Date> {
  size_t operator()(castql::Date d) const { return std::hash<int64_t>{}(d.days); }
};
template <> struct std::hash<castql::Time> {
  size_t operator()(castql::Time t) const { return std::hash<int64_t>{}(t.micros); }
};
template <> struct std::hash<castql::TimeTz> {
  size_t operator()(castql::TimeTz t) const { return std::hash<int64_t>{}(t.micros * 100003 + t.offset); }
};
template <> struct std::hash<castql::TimestampTz> {
  size_t operator()(castql::TimestampTz t) const { return std::hash<int64_t>{}(t.micros); }
};
template <> struct std::hash<castql::Timestamp> {
  size_t operator()(castql::Timestamp t) const { return std::hash<int64_t>{}(t.micros); }
};
template <> struct std::hash<castql::Interval> {
  size_t operator()(const castql::Interval& i) const {
    auto [m, d, u] = i.norm();
    return std::hash<int64_t>{}(m * 31 + d) ^ (std::hash<int64_t>{}(u) * 0x9e3779b97f4a7c15ULL);
  }
};
template <int S> struct std::hash<castql::Dec<S>> {
  size_t operator()(const castql::Dec<S>& d) const {
    uint64_t lo = uint64_t(d.v), hi = uint64_t(d.v >> 64);
    return std::hash<uint64_t>{}(lo ^ (hi * 0x9e3779b97f4a7c15ULL));
  }
};
namespace castql {


// ------------------------------------------------------------ nested types
//
// LIST: List<E> (E is std::optional<...>: elements may be NULL). STRUCT:
// Struct<Names<"a", "b">, A, B>, fields in a tuple. MAP: Map<K, V>, entries
// in insertion order. Comparisons are lexicographic with NULL members
// after every value, and NULL members equal to each other.

template <class R> struct res {
  using type = R;
};
template <class T> struct res<std::optional<T>> {
  using type = T;
};
template <class R> using res_t = typename res<R>::type;

template <size_t N> struct Lit {
  char s[N];
  constexpr Lit(const char (&a)[N]) {
    for (size_t i = 0; i < N; ++i)
      s[i] = a[i];
  }
  constexpr std::string_view view() const { return {s, N - 1}; }
};
template <Lit... N> struct Names {
  static constexpr std::array<std::string_view, sizeof...(N)> names{N.view()...};
};

// ENUM(N...): a value's position; shown (and used as text) by its name.
template <class N> struct Enum {
  using names_t = N;
  uint32_t code = 0;
  operator std::string_view() const { return N::names[code]; }
  bool operator==(const Enum&) const = default;
  auto operator<=>(const Enum&) const = default;
};
template <class T> struct is_enum_t : std::false_type {};
template <class N> struct is_enum_t<Enum<N>> : std::true_type {};
template <class T> constexpr bool is_enum_v = is_enum_t<std::decay_t<T>>::value;
template <class N> bool parse_value(std::string_view s, Enum<N>& out) {
  for (size_t i = 0; i < N::names.size(); ++i)
    if (N::names[i] == s) {
      out.code = uint32_t(i);
      return true;
    }
  return false;
}
struct enum_code_f {
  template <class E> uint32_t operator()(const E& e) const { return e.code; }
};

template <class T> struct List {
  std::vector<T> v;
  using value_type = T;
  size_t size() const { return v.size(); }
  bool empty() const { return v.empty(); }
  auto begin() const { return v.begin(); }
  auto end() const { return v.end(); }
  const T& operator[](size_t i) const { return v[i]; }
};
template <class N, class... T> struct Struct {
  std::tuple<T...> t;
  using names = N;
};
template <class K, class V> struct Map {
  std::vector<std::pair<K, V>> v;
  size_t size() const { return v.size(); }
  auto begin() const { return v.begin(); }
  auto end() const { return v.end(); }
};

template <class T> struct is_list : std::false_type {};
template <class T> struct is_list<List<T>> : std::true_type {};
template <class T> struct is_struct : std::false_type {};
template <class N, class... T> struct is_struct<Struct<N, T...>> : std::true_type {};
template <class T> struct is_map : std::false_type {};
template <class K, class V> struct is_map<Map<K, V>> : std::true_type {};
template <class T>
constexpr bool is_nested_v = is_list<std::decay_t<T>>::value || is_struct<std::decay_t<T>>::value ||
                             is_map<std::decay_t<T>>::value;

// Three-way comparison of members: NULL after values, NULL = NULL.
template <class T> int member_cmp(const T& a, const T& b);
template <class K, class V> int member_cmp(const std::pair<K, V>& a, const std::pair<K, V>& b);
template <class T> int list_cmp(const T& a, const T& b) {
  size_t n = std::min(a.size(), b.size());
  auto ia = a.begin(), ib = b.begin();
  for (size_t i = 0; i < n; ++i, ++ia, ++ib)
    if (int c = member_cmp(*ia, *ib))
      return c;
  return a.size() < b.size() ? -1 : a.size() > b.size() ? 1 : 0;
}
template <class T> int member_cmp(const T& a, const T& b) {
  if constexpr (is_opt_v<T>) {
    if (!a || !b)
      return !a && !b ? 0 : !a ? 1 : -1;
    return member_cmp(*a, *b);
  } else if constexpr (is_list<T>::value || is_map<T>::value) {
    return list_cmp(a, b);
  } else if constexpr (is_struct<T>::value) {
    int c = 0;
    std::apply(
        [&](const auto&... x) {
          std::apply([&](const auto&... y) { ((c = c ? c : member_cmp(x, y)), ...); }, b.t);
        },
        a.t);
    return c;
  } else {
    return a < b ? -1 : b < a ? 1 : 0;
  }
}
template <class K, class V> int member_cmp(const std::pair<K, V>& a, const std::pair<K, V>& b) {
  if (int c = member_cmp(a.first, b.first))
    return c;
  return member_cmp(a.second, b.second);
}
#define CASTQL_COMMA ,
#define CASTQL_NESTED_OPS(TPL, T)                                                                    \
  TPL bool operator==(const T& a, const T& b) { return member_cmp(a, b) == 0; }                   \
  TPL bool operator!=(const T& a, const T& b) { return member_cmp(a, b) != 0; }                   \
  TPL bool operator<(const T& a, const T& b) { return member_cmp(a, b) < 0; }                     \
  TPL bool operator<=(const T& a, const T& b) { return member_cmp(a, b) <= 0; }                   \
  TPL bool operator>(const T& a, const T& b) { return member_cmp(a, b) > 0; }                     \
  TPL bool operator>=(const T& a, const T& b) { return member_cmp(a, b) >= 0; }
CASTQL_NESTED_OPS(template <class E>, List<E>)
CASTQL_NESTED_OPS(template <class K CASTQL_COMMA class V>, Map<K CASTQL_COMMA V>)
CASTQL_NESTED_OPS(template <class N CASTQL_COMMA class... F>, Struct<N CASTQL_COMMA F...>)

// The text of nested values: `[1, NULL]`, `{'a': x}`, `{k=v}`; a
// string member is quoted ('...', with \' and \\) if it is empty, has
// surrounding spaces, is "NULL" or contains one of ,:=[]{}()'"\ .
void nested_str(std::string& o, std::string_view s, bool always);
template <class T> void put_nested(std::string& o, const T& x);
template <class T>
  requires(is_nested_v<T>)
std::string to_text(const T& x) {
  std::string o;
  put_nested(o, x);
  return o;
}
template <class T> void put_nested(std::string& o, const T& x) {
  if constexpr (is_opt_v<T>) {
    if (x)
      put_nested(o, *x);
    else
      o += "NULL";
  } else if constexpr (std::is_convertible_v<T, std::string_view>) {
    nested_str(o, std::string_view(x), false);
  } else if constexpr (is_list<T>::value) {
    o += '[';
    bool first = true;
    for (const auto& e : x) {
      if (!first)
        o += ", ";
      first = false;
      put_nested(o, e);
    }
    o += ']';
  } else if constexpr (is_map<T>::value) {
    o += '{';
    bool first = true;
    for (const auto& [k, v] : x) {
      if (!first)
        o += ", ";
      first = false;
      put_nested(o, k);
      o += '=';
      put_nested(o, v);
    }
    o += '}';
  } else if constexpr (is_struct<T>::value) {
    o += '{';
    size_t i = 0;
    std::apply(
        [&](const auto&... f) {
          ((o += (i ? ", " : ""), nested_str(o, T::names::names[i], true), o += ": ", put_nested(o, f),
            ++i),
           ...);
        },
        x.t);
    o += '}';
  } else {
    // Quoted like strings when needed (times and timestamps contain ':').
    nested_str(o, to_text(x), false);
  }
}

template <class T, class X> T nested_cast(const X& x);
// Converts a value into the storage type R (used whenever a value is stored).
template <class R, class X> inline R conv(const X& x) {
  if constexpr (std::is_same_v<std::decay_t<X>, std::nullopt_t>) {
    return R{};
  } else if constexpr (is_opt<R>::value) {
    using I = typename is_opt<R>::inner;
    if constexpr (is_opt_v<X>) {
      if (!x)
        return R{};
      return R{conv<I>(*x)};
    } else {
      return R{conv<I>(x)};
    }
  } else {
    static_assert(!is_opt_v<X>, "nullable value stored in non-null slot");
    if constexpr (std::is_same_v<R, std::string>)
      return std::string(x);
    else if constexpr (is_nested_v<R> && !std::is_same_v<R, std::decay_t<X>>)
      return nested_cast<R>(x);
    else
      return static_cast<R>(x);
  }
}

bool parse_int(std::string_view s, int64_t& out);
bool parse_i128(std::string_view s, __int128& out);
bool parse_float(std::string_view s, double& out);
bool iequals(std::string_view a, std::string_view b);
bool parse_bool(std::string_view s, bool& out);

template <class T> constexpr int dec_scale();
// Exact fast path for plain decimals ([-]digits[.digits], at most 15
// significant digits): the integer and the power of ten are exact doubles,
// so one division is correctly rounded (Clinger). Anything else: false.
inline bool parse_float_fast(std::string_view s, double& out) {
  static constexpr double POW10[] = {1e0,  1e1,  1e2,  1e3,  1e4,  1e5,  1e6,  1e7,
                                     1e8,  1e9,  1e10, 1e11, 1e12, 1e13, 1e14, 1e15,
                                     1e16, 1e17, 1e18, 1e19, 1e20, 1e21, 1e22};
  size_t i = 0, n = s.size();
  bool neg = false;
  if (i < n && (s[i] == '-' || s[i] == '+'))
    neg = s[i++] == '-';
  uint64_t v = 0;
  int digits = 0, frac = 0;
  for (; i < n && unsigned(s[i] - '0') <= 9; ++i, ++digits)
    v = v * 10 + unsigned(s[i] - '0');
  if (i < n && s[i] == '.') {
    ++i;
    for (; i < n && unsigned(s[i] - '0') <= 9; ++i, ++digits, ++frac)
      v = v * 10 + unsigned(s[i] - '0');
  }
  if (i != n || digits == 0 || digits > 15)
    return false;
  double r = double(v);
  if (frac)
    r /= POW10[frac];
  out = neg ? -r : r;
  return true;
}

template <class T> inline bool parse_value(std::string_view s, T& out) {
  if constexpr (std::is_same_v<T, int64_t>)
    return parse_int(trim_ws(s), out);
  else if constexpr (is_int_v<T>) {
    __int128 v;
    if (!parse_i128(trim_ws(s), v) || !int_fits<T>(v))
      return false;
    out = T(v);
    return true;
  } else if constexpr (std::is_same_v<T, double>) {
    if (parse_float_fast(s, out))
      return true;
    return parse_float(trim_ws(s), out);
  }
  else if constexpr (std::is_same_v<T, bool>)
    return parse_bool(trim_ws(s), out);
  else if constexpr (std::is_same_v<T, Date>) {
    // Fast path: exactly YYYY-MM-DD (year 0001 to 9999).
    if (s.size() == 10 && s[4] == '-' && s[7] == '-') {
      const unsigned char* p = reinterpret_cast<const unsigned char*>(s.data());
      unsigned a = p[0] - '0', b = p[1] - '0', c = p[2] - '0', e = p[3] - '0';
      unsigned f = p[5] - '0', g = p[6] - '0', h = p[8] - '0', k = p[9] - '0';
      if (!((a > 9) | (b > 9) | (c > 9) | (e > 9) | (f > 9) | (g > 9) | (h > 9) | (k > 9))) {
        static constexpr int16_t before[13] = {0, 0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334};
        static constexpr int8_t len[13] = {0, 31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31};
        int64_t y = a * 1000 + b * 100 + c * 10 + e, m = f * 10 + g, d = h * 10 + k;
        if (y == 0 || unsigned(m - 1) > 11)
          return false;
        int64_t leap = (y % 4 == 0) & ((y % 100 != 0) | (y % 400 == 0));
        if (d < 1 || d > len[m] + (m == 2) * leap)
          return false;
        // Days since 0001-01-01, shifted to 1970-01-01.
        int64_t y1 = y - 1;
        int64_t days = y1 * 365 + y1 / 4 - y1 / 100 + y1 / 400 + before[m] + (m > 2) * leap + d - 1;
        out = Date{int32_t(days - 719162)};
        return true;
      }
    }
    if (parse_date(s, out))
      return true;
    Timestamp t;
    if (!parse_timestamp(s, t))
      return false;
    out = Date{int32_t(ts_days(t))};
    return true;
  }
  else if constexpr (std::is_same_v<T, Timestamp>)
    return parse_timestamp(s, out);
  else if constexpr (std::is_same_v<T, TimestampTz>)
    return parse_timestamptz(s, out);
  else if constexpr (std::is_same_v<T, Time>)
    return parse_time(s, out);
  else if constexpr (std::is_same_v<T, TimeTz>)
    return parse_timetz(s, out);
  else if constexpr (std::is_same_v<T, Interval>)
    return parse_interval(s, out);
  else
    return parse_decimal(s, dec_scale<T>(), out.v);
}
template <class T> constexpr int dec_scale() {
  return [] <int S>(Dec<S>*) { return S; }((T*)nullptr);
}
template <class T> inline std::string type_name() {
  if constexpr (is_int_v<T>)
    return int_label<T>();
  else if constexpr (std::is_same_v<T, double>)
    return "DOUBLE";
  else if constexpr (std::is_same_v<T, bool>)
    return "BOOL";
  else if constexpr (std::is_same_v<T, Date>)
    return "DATE";
  else if constexpr (std::is_same_v<T, Timestamp>)
    return "TIMESTAMP";
  else if constexpr (std::is_same_v<T, TimestampTz>)
    return "TIMESTAMP WITH TIME ZONE";
  else if constexpr (std::is_same_v<T, Time>)
    return "TIME";
  else if constexpr (std::is_same_v<T, TimeTz>)
    return "TIME WITH TIME ZONE";
  else if constexpr (std::is_same_v<T, Interval>)
    return "INTERVAL";
  else if constexpr (is_enum_v<T>) {
    std::string s = "ENUM(";
    for (size_t i = 0; i < T::names_t::names.size(); ++i) {
      if (i)
        s += ", ";
      s += '\'';
      for (char c : T::names_t::names[i]) {
        s += c;
        if (c == '\'')
          s += c;
      }
      s += '\'';
    }
    return s + ")";
  } else
    return "DECIMAL";
}

// CAST(x AS T); with Try (TRY_CAST) failures give NULL instead of an error.
#define CASTQL_CAST_FAIL(msg)                                                    \
  do {                                                                         \
    if constexpr (Try)                                                         \
      return Ret{};                                                            \
    else                                                                       \
      fail(msg);                                                               \
  } while (0)

template <class T, bool Try = false> struct cast_f;
template <int W, int S, bool Try = false> struct cast_dec_f;
// A member converted to type U (NULL stays NULL).
template <class U, class X> U member_cast(const X& x) {
  if constexpr (std::is_same_v<std::decay_t<X>, std::nullopt_t>) {
    return U{};
  } else if constexpr (is_opt_v<U>) {
    if constexpr (is_opt_v<X>) {
      if (!x)
        return U{};
      return U{member_cast<typename is_opt<U>::inner>(*x)};
    } else {
      return U{member_cast<typename is_opt<U>::inner>(x)};
    }
  } else if constexpr (std::is_same_v<std::decay_t<X>, U>) {
    return x;
  } else if constexpr (is_dec_v<U>) {
    return cast_dec_f<38, dec_scale<U>(), false>{}(x);
  } else {
    return cast_f<U>{}(x);
  }
}
template <class T, class X> T nested_cast(const X& x) {
  T out{};
  if constexpr (is_list<T>::value && is_list<X>::value) {
    out.v.reserve(x.size());
    for (const auto& e : x)
      out.v.push_back(member_cast<typename T::value_type>(e));
  } else if constexpr (is_map<T>::value && is_map<X>::value) {
    using P = typename decltype(out.v)::value_type;
    for (const auto& [k, v] : x)
      out.v.emplace_back(member_cast<typename P::first_type>(k), member_cast<typename P::second_type>(v));
  } else if constexpr (is_struct<T>::value && is_struct<X>::value) {
    static_assert(std::tuple_size_v<decltype(out.t)> == std::tuple_size_v<decltype(x.t)>);
    [&]<size_t... I>(std::index_sequence<I...>) {
      ((std::get<I>(out.t) = member_cast<std::tuple_element_t<I, decltype(out.t)>>(std::get<I>(x.t))), ...);
    }(std::make_index_sequence<std::tuple_size_v<decltype(out.t)>>{});
  } else {
    static_assert(sizeof(T) == 0, "unsupported nested cast");
  }
  return out;
}

template <class T, bool Try> struct cast_f {
  using Ret = std::conditional_t<Try, std::optional<T>, T>;
  template <class X> Ret operator()(const X& x) const {
    if constexpr (is_nested_v<T>) {
      return nested_cast<T>(x);
    } else if constexpr (std::is_same_v<T, std::string>) {
      if constexpr (std::is_convertible_v<X, std::string_view>)
        return std::string(std::string_view(x));
      else
        return to_text(x);
    } else if constexpr (std::is_convertible_v<X, std::string_view>) {
      std::string_view s(x);
      T out{};
      if (!parse_value(s, out))
        CASTQL_CAST_FAIL("Conversion Error: Could not convert string '" + std::string(s) + "' to " +
                       type_name<T>());
      return out;
    } else if constexpr (is_int_v<T> && is_dec_v<X>) {
      __int128 r = rescale(x.v, dec_scale<X>(), 0);
      if (!int_fits<T>(r))
        CASTQL_CAST_FAIL("Conversion Error: Type DECIMAL with value " + to_text(x) +
                       " can't be cast because the value is out of range for the destination type " +
                       int_label<T>());
      return T(r);
    } else if constexpr (std::is_same_v<T, Date> && std::is_same_v<X, Timestamp>) {
      return Date{int32_t(ts_days(x))};
    } else if constexpr (std::is_same_v<T, TimestampTz> && std::is_same_v<X, Timestamp>) {
      return from_local(x);
    } else if constexpr (std::is_same_v<T, TimestampTz> && std::is_same_v<X, Date>) {
      return from_local(Timestamp(x));
    } else if constexpr (std::is_same_v<T, Timestamp> && std::is_same_v<X, TimestampTz>) {
      return to_local(x);
    } else if constexpr (std::is_same_v<T, Date> && std::is_same_v<X, TimestampTz>) {
      return Date{int32_t(ts_days(to_local(x)))};
    } else if constexpr (std::is_same_v<T, Time> && std::is_same_v<X, Timestamp>) {
      return Time{ts_time(x)};
    } else if constexpr (std::is_same_v<T, Time> && std::is_same_v<X, TimeTz>) {
      return Time{x.micros};
    } else if constexpr (std::is_same_v<T, TimeTz> && std::is_same_v<X, Time>) {
      // In the session time zone, with today's offset.
      return TimeTz(x.micros, local_offset(query_start()));
    } else if constexpr (std::is_same_v<T, TimeTz> && std::is_same_v<X, Timestamp>) {
      return TimeTz(ts_time(x), 0);
    } else if constexpr (std::is_same_v<T, TimeTz> && std::is_same_v<X, TimestampTz>) {
      return timetz_of(x);
    } else if constexpr (is_int_v<T> && std::is_floating_point_v<X>) {
      // DOUBLE -> integer rounds half to even.
      double r = std::nearbyint(x);
      bool ok = r >= double(int_min<T>()) &&
                r < -2.0 * double(int_min<T>()) + double(int_min<T>() == 0);
      if constexpr (!is_signed_int_v<T>)
        ok = ok && r >= 0.0 && r < 2.0 * double(int_max<T>() / 2 + 1);
      if (!ok)
        CASTQL_CAST_FAIL("Conversion Error: Type DOUBLE with value " + to_text(double(x)) +
                       " can't be cast because the value is out of range for the destination type " +
                       int_label<T>());
      return static_cast<T>(r);
    } else if constexpr (is_int_v<T> && is_int_v<X>) {
      if (!int_fits<T>(__int128(x)))
        CASTQL_CAST_FAIL("Conversion Error: Type " + int_label<X>() + " with value " + to_text(x) +
                       " can't be cast because the value is out of range for the destination type " +
                       int_label<T>());
      return T(x);
    } else {
      return static_cast<T>(x);
    }
  }
};
template <class T, class X> inline auto cast(const X& x) {
  return lift(cast_f<T>{}, x);
}
template <class T, class X> inline std::optional<T> try_cast(const X& x) {
  if (is_null(x))
    return std::nullopt;
  return cast_f<T, true>{}(val(x));
}
// CAST(x AS DECIMAL(W, S))
template <int W, int S, bool Try> struct cast_dec_f {
  using Ret = std::conditional_t<Try, std::optional<Dec<S>>, Dec<S>>;
  template <class X> Ret operator()(const X& x) const {
    __int128 v;
    if constexpr (std::is_convertible_v<X, std::string_view>) {
      if (!parse_decimal(std::string_view(x), S, v))
        CASTQL_CAST_FAIL("Conversion Error: Could not convert string '" +
                       std::string(std::string_view(x)) + "' to DECIMAL(" + std::to_string(W) +
                       "," + std::to_string(S) + ")");
    } else if constexpr (is_dec_v<X>) {
      v = rescale(x.v, dec_scale<X>(), S);
    } else if constexpr (std::is_floating_point_v<X>) {
      long double r = std::roundl((long double)x * (long double)double(pow10_i128(S)));
      if (!(std::fabs(r) < 1e38L))
        CASTQL_CAST_FAIL("Conversion Error: Could not cast value " + to_text(double(x)) +
                       " to DECIMAL");
      v = (__int128)r;
    } else {
      v = rescale(__int128(x), 0, S);
    }
    if constexpr (Try) {
      if (v >= pow10_i128(W) || v <= -pow10_i128(W))
        return Ret{};
    }
    check_width(v, W, to_text(Dec<S>::raw(v)));
    return Dec<S>::raw(v);
  }
};
template <int W, int S, class X> inline auto cast_dec(const X& x) {
  return lift(cast_dec_f<W, S>{}, x);
}
template <int W, int S, class X> inline std::optional<Dec<S>> try_cast_dec(const X& x) {
  if (is_null(x))
    return std::nullopt;
  return cast_dec_f<W, S, true>{}(val(x));
}
#undef CASTQL_CAST_FAIL

// ------------------------------------------------------------------- operators

#define CASTQL_LIFT2(name, expr)                                                 \
  struct name##_f {                                                            \
    template <class A, class B>                                                \
    auto operator()(const A& a, const B& b) const {                            \
      return expr;                                                             \
    }                                                                          \
  };                                                                           \
  template <class A, class B> inline auto name(const A& a, const B& b) {       \
    return lift(name##_f{}, a, b);                                             \
  }

// Integer arithmetic raises an error on overflow.
#define CASTQL_ARITH(name, op, builtin, what)                                    \
  struct name##_f {                                                            \
    template <class A, class B>                                                \
    auto operator()(const A& a, const B& b) const {                            \
      if constexpr (is_int_v<A> && is_int_v<B>) {                              \
        A r; /* the binder casts both operands to the common type */           \
        if (builtin(a, A(b), &r))                                              \
          fail("Out of Range Error: Overflow in " what " of " + int_label<A>() + \
               " (" + to_text(a) + " " #op " " + to_text(A(b)) + ")!");        \
        return r;                                                              \
      } else {                                                                 \
        return a op b;                                                         \
      }                                                                        \
    }                                                                          \
  };                                                                           \
  template <class A, class B> inline auto name(const A& a, const B& b) {       \
    return lift(name##_f{}, a, b);                                             \
  }

CASTQL_ARITH(add, +, __builtin_add_overflow, "addition")
CASTQL_ARITH(sub, -, __builtin_sub_overflow, "subtraction")
CASTQL_ARITH(mul, *, __builtin_mul_overflow, "multiplication")

// Accumulation for SUM/AVG: integers accumulate in 128 bits (SUM of an
// integer type is a HUGEINT).
template <class T> struct sum_acc {
  using type = std::conditional_t<is_int_v<T>, __int128, T>;
};
template <class T> using sum_acc_t = typename sum_acc<T>::type;
template <class T, class V> inline void acc_add(T& acc, const V& v) {
  if constexpr (std::is_same_v<T, __int128>) {
    if (__builtin_add_overflow(acc, __int128(v), &acc))
      fail("Out of Range Error: Overflow in SUM");
  } else if constexpr (is_dec_v<T>) {
    if constexpr (is_dec_v<V>)
      acc = acc + v;
    else
      acc = acc + T(v);
  } else {
    acc += double(v);
  }
}
// AVG: exact sums divided in long double.
template <class T> inline double avg_out(const T& acc, int64_t n) {
  if constexpr (std::is_same_v<T, __int128>)
    return double((long double)acc / (long double)n);
  else if constexpr (is_dec_v<T>)
    return double((long double)acc.v / (long double)(double(n) * double(pow10_i128(dec_scale<T>()))));
  else
    return acc / double(n);
}
template <class R, class T> inline R sum_out(const T& acc) {
  if constexpr (std::is_same_v<T, __int128> && is_int_v<R>) {
    if (!int_fits<R>(acc))
      fail("Out of Range Error: Overflow in SUM");
    return R(acc);
  } else {
    return R(acc);
  }
}
CASTQL_LIFT2(eq, a == b)
CASTQL_LIFT2(ne, a != b)
CASTQL_LIFT2(lt, a < b)
CASTQL_LIFT2(le, a <= b)
CASTQL_LIFT2(gt, a > b)
CASTQL_LIFT2(ge, a >= b)

// `/` always divides as floating point (an INTERVAL by an integer).
struct fdiv_f {
  template <class A, class B> auto operator()(const A& a, const B& b) const {
    if constexpr (std::is_same_v<A, Interval>)
      return interval_div(a, b);
    else
      return double(a) / double(b);
  }
};
template <class A, class B> inline auto fdiv(const A& a, const B& b) {
  return lift(fdiv_f{}, a, b);
}

// `//` divides integers (truncating), floats normally.
struct idiv_f {
  template <class A, class B> auto operator()(const A& a, const B& b) const {
    if constexpr (is_int_v<A> && is_int_v<B>) {
      if (b == 0)
        fail("Invalid Input Error: Division by zero");
      if constexpr (is_signed_int_v<A>)
        if (__int128(a) == int_min<A>() && b == B(-1))
          fail("Out of Range Error: Overflow in division of " + to_text(a) + " / " +
               to_text(b));
      return A(a / A(b));
    } else {
      return double(a) / double(b);
    }
  }
};
template <class A, class B> inline auto idiv(const A& a, const B& b) {
  return lift(idiv_f{}, a, b);
}

struct mod_f {
  template <class A, class B> auto operator()(const A& a, const B& b) const {
    if constexpr (is_dec_v<A>) {
      return a % b;
    } else if constexpr (is_int_v<A> && is_int_v<B>) {
      if (b == 0)
        fail("Invalid Input Error: Division by zero");
      if constexpr (is_signed_int_v<A>)
        if (b == B(-1))
          return A(0);
      return A(a % A(b));
    } else {
      return std::fmod(double(a), double(b));
    }
  }
};
template <class A, class B> inline auto mod(const A& a, const B& b) {
  return lift(mod_f{}, a, b);
}

struct neg_f {
  template <class A> auto operator()(const A& a) const {
    if constexpr (is_int_v<A>) {
      if ((is_signed_int_v<A> && __int128(a) == int_min<A>()) || (!is_signed_int_v<A> && a != 0))
        fail("Out of Range Error: Overflow in negation of integer!");
      return A(-a);
    } else {
      return -a;
    }
  }
};
template <class A> inline auto neg(const A& a) { return lift(neg_f{}, a); }

struct not_f {
  bool operator()(bool a) const { return !a; }
};
template <class A> inline auto not3(const A& a) { return lift(not_f{}, a); }

// Three-valued logic.
template <class A, class B> inline auto and3(const A& a, const B& b) {
  if constexpr (!is_opt_v<A> && !is_opt_v<B>) {
    return bool(a && b);
  } else {
    if ((!is_null(a) && !val(a)) || (!is_null(b) && !val(b)))
      return std::optional<bool>(false);
    if (is_null(a) || is_null(b))
      return std::optional<bool>{};
    return std::optional<bool>(true);
  }
}
template <class A, class B> inline auto or3(const A& a, const B& b) {
  if constexpr (!is_opt_v<A> && !is_opt_v<B>) {
    return bool(a || b);
  } else {
    if ((!is_null(a) && val(a)) || (!is_null(b) && val(b)))
      return std::optional<bool>(true);
    if (is_null(a) || is_null(b))
      return std::optional<bool>{};
    return std::optional<bool>(false);
  }
}

// ------------------------------------------------------------------- functions

struct text_f {
  template <class A> std::string operator()(const A& a) const {
    if constexpr (std::is_convertible_v<A, std::string_view>)
      return std::string(std::string_view(a));
    else
      return to_text(a);
  }
};

struct concat_f {
  template <class A, class B>
  std::string operator()(const A& a, const B& b) const {
    return text_f{}(a) + text_f{}(b);
  }
};
template <class A, class B> inline auto concat(const A& a, const B& b) {
  return lift(concat_f{}, a, b);
}

// CONCAT(...) treats NULL as the empty string.
template <class... A> inline std::string concat_all(const A&... a) {
  std::string r;
  ((is_null(a) ? void() : void(r += text_f{}(val(a)))), ...);
  return r;
}

// UPPER / LOWER with simple (one-to-one) Unicode case mapping.
std::string case_map(std::string_view s, bool upper);
struct upper_f {
  std::string operator()(std::string_view s) const { return case_map(s, true); }
};
struct lower_f {
  std::string operator()(std::string_view s) const { return case_map(s, false); }
};
// Letters without their accents (decomposed, combining marks removed).
std::string strip_accents(std::string_view s);
struct strip_accents_f {
  std::string operator()(std::string_view s) const { return strip_accents(s); }
};
// The comparison keys of COLLATE NOCASE, NOACCENT and both.
struct coll_nocase_f {
  std::string operator()(std::string_view s) const { return case_map(s, false); }
};
struct coll_noaccent_f {
  std::string operator()(std::string_view s) const { return strip_accents(s); }
};
struct coll_both_f {
  std::string operator()(std::string_view s) const { return case_map(strip_accents(s), false); }
};
// The key of an ICU collation (COLLATE en_us, ...): the system ICU's sort
// key, bytes in the collation's order (libicu, loaded when needed).
struct coll_icu_f {
  std::string operator()(std::string_view s, std::string_view locale) const;
};
// COLLATE NFC's key: the string in Unicode normalization form C (ICU).
struct coll_nfc_f {
  std::string operator()(std::string_view s) const;
};
// UTF-8 helpers: strings are byte strings, functions count code points.
inline bool utf8_cont(char c) { return ((unsigned char)c & 0xC0) == 0x80; }
// Whether bytes are valid UTF-8 (no overlongs, surrogates or code points
// past U+10FFFF).
inline bool utf8_valid(std::string_view s) {
  const unsigned char* p = reinterpret_cast<const unsigned char*>(s.data());
  const unsigned char* e = p + s.size();
  while (p < e) {
    unsigned c = *p++;
    if (c < 0x80)
      continue;
    int n = c >= 0xF0 ? 3 : c >= 0xE0 ? 2 : c >= 0xC2 ? 1 : -1;
    if (n < 0 || c > 0xF4 || e - p < n)
      return false;
    uint32_t cp = c & (0x3F >> n);
    for (int k = 0; k < n; ++k) {
      if ((p[k] & 0xC0) != 0x80)
        return false;
      cp = cp << 6 | (p[k] & 0x3F);
    }
    if ((n == 2 && cp < 0x800) || (n == 3 && (cp < 0x10000 || cp > 0x10FFFF)) || (cp >= 0xD800 && cp <= 0xDFFF))
      return false;
    p += n;
  }
  return true;
}
inline int64_t utf8_len(std::string_view s) {
  int64_t n = 0;
  for (char c : s)
    n += !utf8_cont(c);
  return n;
}
// Byte offset of code point `cp` (clamped to the end).
inline size_t utf8_offset(std::string_view s, int64_t cp) {
  size_t i = 0;
  for (; i < s.size() && cp > 0; --cp)
    for (++i; i < s.size() && utf8_cont(s[i]); ++i) {
    }
  return i;
}
struct length_f {
  int64_t operator()(std::string_view s) const { return utf8_len(s); }
};
struct trim_f {
  int mode; // 0 both, 1 leading, 2 trailing
  std::string operator()(std::string_view s) const {
    size_t b = 0, e = s.size();
    if (mode != 2)
      while (b < e && std::isspace((unsigned char)s[b]))
        ++b;
    if (mode != 1)
      while (e > b && std::isspace((unsigned char)s[e - 1]))
        --e;
    return std::string(s.substr(b, e - b));
  }
};
struct replace_f {
  std::string operator()(std::string_view s, std::string_view from,
                         std::string_view to) const;
};
// SUBSTR(s, start [, len]): 1-based start in code points; a negative start
// counts from the end.
struct substr_f {
  std::string operator()(std::string_view s, int64_t start) const {
    return (*this)(s, start, INT64_MAX / 2);
  }
  std::string operator()(std::string_view s, int64_t start, int64_t len) const {
    int64_t n = utf8_len(s);
    int64_t b = start > 0 ? start - 1 : (start < 0 ? n + start : -1);
    int64_t e = len > INT64_MAX / 4 ? n : b + len;
    b = std::max<int64_t>(b, 0);
    e = std::min<int64_t>(e, n);
    if (e <= b)
      return std::string();
    size_t bo = utf8_offset(s, b), eo = utf8_offset(s, e);
    return std::string(s.substr(bo, eo - bo));
  }
};
struct abs_f {
  template <class A> A operator()(const A& a) const {
    if constexpr (is_int_v<A>) {
      if constexpr (is_signed_int_v<A>) {
        if (__int128(a) == int_min<A>())
          fail("Out of Range Error: Overflow on abs(" + to_text(a) + ")");
        return a < 0 ? A(-a) : a;
      } else {
        return a;
      }
    } else {
      return a < 0 ? -a : a;
    }
  }
};
struct round_f {
  template <class A> A operator()(A a) const {
    if constexpr (is_int_v<A>)
      return a;
    else
      return std::round(a);
  }
  template <class A> A operator()(A a, int64_t n) const {
    if constexpr (is_int_v<A>) {
      return a;
    } else {
      double p = std::pow(10.0, (double)n);
      return std::round(a * p) / p;
    }
  }
};
struct floor_f {
  template <class A> A operator()(A a) const {
    if constexpr (is_int_v<A>)
      return a;
    else
      return std::floor(a);
  }
};
struct ceil_f {
  template <class A> A operator()(A a) const {
    if constexpr (is_int_v<A>)
      return a;
    else
      return std::ceil(a);
  }
};
// ROUND/FLOOR/CEIL of DECIMAL(w, S) to N fractional digits: DECIMAL(w, N),
// or DECIMAL(w, 0) holding a multiple of 10^-N when N < 0.
template <int S, int N> struct round_dec_f {
  Dec<(N < 0 ? 0 : N)> operator()(const Dec<S>& a) const {
    constexpr int T = N < 0 ? 0 : N;
    if constexpr (N >= S) {
      return Dec<T>::raw(rescale(a.v, S, T));
    } else {
      __int128 r = rescale(a.v, S, N < 0 ? 0 : N);
      if constexpr (N < 0)
        r = rescale(rescale(r, -N, 0), 0, -N);
      return Dec<T>::raw(r);
    }
  }
};
template <int S> struct floor_dec_f {
  Dec<0> operator()(const Dec<S>& a) const {
    __int128 p = pow10_i128(S), q = a.v / p;
    return Dec<0>::raw(a.v % p != 0 && a.v < 0 ? q - 1 : q);
  }
};
template <int S> struct ceil_dec_f {
  Dec<0> operator()(const Dec<S>& a) const {
    __int128 p = pow10_i128(S), q = a.v / p;
    return Dec<0>::raw(a.v % p != 0 && a.v > 0 ? q + 1 : q);
  }
};
struct sqrt_f {
  double operator()(double a) const { return std::sqrt(a); }
};
struct power_f {
  double operator()(double a, double b) const { return std::pow(a, b); }
};

template <class F, class... A> inline auto call(F f, const A&... a) {
  return lift(f, a...);
}

template <class R, class A> inline R coalesce(const A& a) { return conv<R>(a); }
template <class R, class A, class... Rest>
inline R coalesce(const A& a, const Rest&... rest) {
  if (!is_null(a))
    return conv<R>(val(a));
  return coalesce<R>(rest...);
}

template <class R, class A, class B> inline R nullif(const A& a, const B& b) {
  if (is_null(a))
    return R{};
  if (!is_null(b) && val(a) == val(b))
    return R{};
  return conv<R>(val(a));
}

// LIKE with % and _ wildcards (iterative, with backtracking on the last %).
bool like_match(std::string_view s, std::string_view p, bool ci);
struct like_f {
  bool ci;
  bool operator()(std::string_view s, std::string_view p) const {
    return like_match(s, p, ci);
  }
};

// string_agg(x, sep ORDER BY ...): sorts the collected (keys, value) pairs.
template <class V, class Less>
inline std::optional<std::string> string_agg_sorted(const V& items, std::string_view sep,
                                                    Less less) {
  if (items.empty())
    return std::nullopt;
  std::vector<const typename V::value_type*> p;
  p.reserve(items.size());
  for (const auto& it : items)
    p.push_back(&it);
  std::stable_sort(p.begin(), p.end(), [&](auto* a, auto* b) { return less(*a, *b); });
  std::string r;
  for (size_t i = 0; i < p.size(); ++i) {
    if (i)
      r += sep;
    r += p[i]->second;
  }
  return r;
}

// ---------------------------------------------------------- more math

#define CASTQL_DFN(name, expr)                                                   \
  struct name##_f {                                                            \
    double operator()(double x) const { return expr; }                         \
  };
CASTQL_DFN(ln, std::log(x))
CASTQL_DFN(log10, std::log10(x))
CASTQL_DFN(log2, std::log2(x))
CASTQL_DFN(exp, std::exp(x))
CASTQL_DFN(sin, std::sin(x))
CASTQL_DFN(cos, std::cos(x))
CASTQL_DFN(tan, std::tan(x))
CASTQL_DFN(asin, std::asin(x))
CASTQL_DFN(acos, std::acos(x))
CASTQL_DFN(atan, std::atan(x))
CASTQL_DFN(cot, 1.0 / std::tan(x))
CASTQL_DFN(cbrt, std::cbrt(x))
CASTQL_DFN(degrees, x * 180.0 / 3.14159265358979323846)
CASTQL_DFN(radians, x * 3.14159265358979323846 / 180.0)
CASTQL_DFN(trunc, std::trunc(x))
CASTQL_DFN(gamma, std::tgamma(x))
CASTQL_DFN(lgamma, std::lgamma(x))
// even(x): away from zero to the next even integer.
CASTQL_DFN(even, ([](double v) {
           double r = v >= 0 ? std::ceil(v) : std::floor(v);
           if (std::fmod(r, 2.0) != 0)
             r += v >= 0 ? 1 : -1;
           return r;
         })(x))
struct logb_f {
  double operator()(double b, double x) const { return std::log(x) / std::log(b); }
};
struct atan2_f {
  double operator()(double y, double x) const { return std::atan2(y, x); }
};
struct isnan_f {
  bool operator()(double x) const { return std::isnan(x); }
};
struct isinf_f {
  bool operator()(double x) const { return std::isinf(x); }
};
struct isfinite_f {
  bool operator()(double x) const { return std::isfinite(x); }
};
struct sign_f {
  template <class A> int8_t operator()(const A& a) const {
    if constexpr (is_dec_v<A>)
      return int8_t((a.v > 0) - (a.v < 0));
    else if constexpr (std::is_floating_point_v<A>)
      return std::isnan(a) ? 0 : int8_t((a > 0) - (a < 0));
    else if constexpr (is_signed_int_v<A>)
      return int8_t((a > 0) - (a < 0));
    else
      return int8_t(a > 0);
  }
};
// TRUNC of DECIMAL(w, S): toward zero, DECIMAL(w, 0).
template <int S> struct trunc_dec_f {
  Dec<0> operator()(const Dec<S>& a) const { return Dec<0>::raw(a.v / pow10_i128(S)); }
};
struct gcd_f {
  int64_t operator()(int64_t a, int64_t b) const;
};
struct lcm_f {
  int64_t operator()(int64_t a, int64_t b) const;
};
struct factorial_f {
  __int128 operator()(int64_t n) const;
};
template <class A> inline auto to_unsigned(A a) {
  if constexpr (std::is_same_v<A, __int128>)
    return (unsigned __int128)a;
  else
    return std::make_unsigned_t<A>(a);
}
struct bit_count_f {
  template <class A> int8_t operator()(A a) const {
    auto u = to_unsigned(a);
    int8_t n = 0;
    for (; u; u &= u - 1)
      ++n;
    return n;
  }
};
// Bitwise operators; the binder casts both operands to one type.
struct band_f {
  template <class A, class B> A operator()(A a, B b) const { return A(a & A(b)); }
};
struct bor_f {
  template <class A, class B> A operator()(A a, B b) const { return A(a | A(b)); }
};
struct bxor_f {
  template <class A, class B> A operator()(A a, B b) const { return A(a ^ A(b)); }
};
struct bnot_f {
  template <class A> A operator()(A a) const { return A(~a); }
};
struct shl_f {
  template <class A> A operator()(A a, int64_t s) const {
    constexpr int bits = sizeof(A) * 8;
    if (s < 0)
      fail("Out of Range Error: Cannot left-shift by negative number " + to_text(s));
    if (s >= bits)
      fail("Out of Range Error: Left-shift value " + to_text(s) + " is out of range");
    if (s == 0)
      return a;
    if constexpr (is_signed_int_v<A>) {
      if (a < 0)
        fail("Out of Range Error: Cannot left-shift negative number " + to_text(a));
      if (__int128(a) >= (__int128(1) << (bits - 1 - s)))
        fail("Out of Range Error: Overflow in left shift (" + to_text(a) + " << " + to_text(s) +
             ")");
    }
    return A(to_unsigned(a) << s);
  }
};
struct shr_f {
  template <class A> A operator()(A a, int64_t s) const {
    if (s < 0 || s >= int64_t(sizeof(A) * 8))
      return A(0);
    return A(a >> s);
  }
};
// GREATEST / LEAST: NULLs are skipped; NULL only if every argument is.
template <class R, bool Greatest, class... A> inline R extreme(const A&... a) {
  R r{};
  bool have = false;
  auto one = [&](const auto& x) {
    if (is_null(x))
      return;
    const auto& v = val(x);
    if (!have || (Greatest ? val(r) < v : v < val(r))) {
      r = conv<R>(v);
      have = true;
    }
  };
  (one(a), ...);
  return r;
}
// hash(...): each value's hash (by its storage
// type: up to 32 bits widened to uint32, NULL a constant), combined left
// to right. hash_dec<W> hashes a DECIMAL stored in W bits.
inline uint64_t duck_murmur(uint64_t x) {
  x ^= x >> 32;
  x *= 0xd6e8feb86659fd93ULL;
  x ^= x >> 32;
  x *= 0xd6e8feb86659fd93ULL;
  x ^= x >> 32;
  return x;
}
inline uint64_t duck_hash_bytes(const char* p, size_t n) {
  uint64_t h = 0xe17a1465ULL ^ (uint64_t(n) * 0xc6a4a7935bd1e995ULL);
  size_t i = 0;
  for (; i + 8 <= n; i += 8) {
    uint64_t w;
    std::memcpy(&w, p + i, 8);
    h ^= w;
    h *= 0xd6e8feb86659fd93ULL;
  }
  if (i < n) {
    uint64_t w = 0;
    std::memcpy(&w, p + i, n - i);
    h ^= w;
    h *= 0xd6e8feb86659fd93ULL;
  }
  return duck_murmur(h);
}
constexpr uint64_t DUCK_NULL_HASH = 0xbf58476d1ce4e5b9ULL;
template <class R, class T> inline R hash_val(const T& x) {
  if constexpr (is_opt_v<T>) {
    return x ? hash_val<R>(*x) : R(DUCK_NULL_HASH);
  } else if constexpr (is_nested_v<T>) {
    // Members combined (not DuckDB's exact value for nested types).
    uint64_t h = 0x2d358dccaa6c78a5ULL;
    auto mix = [&](uint64_t v) { h = duck_murmur(h ^ v) * 0x9e3779b97f4a7c15ULL; };
    if constexpr (is_struct<T>::value) {
      std::apply([&](const auto&... f) { (mix(uint64_t(hash_val<R>(f))), ...); }, x.t);
    } else if constexpr (is_map<T>::value) {
      for (const auto& [k, v] : x) {
        mix(uint64_t(hash_val<R>(k)));
        mix(uint64_t(hash_val<R>(v)));
      }
    } else {
      for (const auto& e : x)
        mix(uint64_t(hash_val<R>(e)));
    }
    return R(h);
  } else if constexpr (std::is_same_v<T, bool>) {
    return duck_murmur(uint32_t(x));
  } else if constexpr (is_int_v<T>) {
    if constexpr (sizeof(T) > 8)
      return duck_murmur(uint64_t(x)) ^ duck_murmur(uint64_t(int64_t(__int128(x) >> 64)));
    else if constexpr (sizeof(T) == 8)
      return duck_murmur(uint64_t(x));
    else
      return duck_murmur(uint32_t(x));
  } else if constexpr (std::is_same_v<T, double>) {
    double v = x == 0 ? 0.0 : x;
    uint64_t b;
    if (std::isnan(v))
      b = 0x7ff8000000000000ULL;
    else
      std::memcpy(&b, &v, 8);
    return duck_murmur(b);
  } else if constexpr (std::is_same_v<T, Date>) {
    return duck_murmur(uint32_t(x.days));
  } else if constexpr (std::is_same_v<T, Timestamp> || std::is_same_v<T, TimestampTz> ||
                       std::is_same_v<T, Time>) {
    return duck_murmur(uint64_t(x.micros));
  } else if constexpr (is_enum_v<T>) {
    return duck_murmur(uint64_t(x.code));
  } else if constexpr (std::is_same_v<T, TimeTz>) {
    // DuckDB's dtime_tz_t bits: the time, then the encoded offset.
    return duck_murmur((uint64_t(x.micros) << 24) | uint64_t(57599 - x.offset));
  } else if constexpr (std::is_same_v<T, Interval>) {
    auto [m, d, us] = x.norm();
    return duck_murmur(uint64_t(m)) ^ duck_murmur(uint64_t(d)) ^ duck_murmur(uint64_t(us));
  } else {
    std::string_view s(x);
    return duck_hash_bytes(s.data(), s.size());
  }
}
template <int W, class R, class T> inline R hash_dec(const T& x) {
  if constexpr (is_opt_v<T>) {
    return x ? hash_dec<W, R>(*x) : R(DUCK_NULL_HASH);
  } else if constexpr (W == 16) {
    return hash_val<R>(int16_t(x.v));
  } else if constexpr (W == 32) {
    return hash_val<R>(int32_t(x.v));
  } else if constexpr (W == 64) {
    return hash_val<R>(int64_t(x.v));
  } else {
    return hash_val<R>(__int128(x.v));
  }
}
template <class R> inline R hash_dec16(const auto& x) { return hash_dec<16, R>(x); }
template <class R> inline R hash_dec32(const auto& x) { return hash_dec<32, R>(x); }
template <class R> inline R hash_dec64(const auto& x) { return hash_dec<64, R>(x); }
template <class R> inline R hash_dec128(const auto& x) { return hash_dec<128, R>(x); }
template <class R, class... A> inline R hash_combine(uint64_t first, const A&... rest) {
  uint64_t h = first;
  ((h = ((h ^ (h >> 32)) * 0xd6e8feb86659fd93ULL) ^ uint64_t(rest)), ...);
  return R(h);
}

template <class R, class... A> inline R greatest(const A&... a) {
  return extreme<R, true>(a...);
}
template <class R, class... A> inline R least(const A&... a) {
  return extreme<R, false>(a...);
}

// ---------------------------------------------------------- more strings

struct strlen_f {
  int64_t operator()(std::string_view s) const { return int64_t(s.size()); }
};
struct bit_length_f {
  int64_t operator()(std::string_view s) const { return int64_t(s.size()) * 8; }
};
struct left_f {
  std::string operator()(std::string_view s, int64_t n) const;
};
struct right_f {
  std::string operator()(std::string_view s, int64_t n) const;
};
struct lpad_f {
  std::string operator()(std::string_view s, int64_t n, std::string_view pad) const;
};
struct rpad_f {
  std::string operator()(std::string_view s, int64_t n, std::string_view pad) const;
};
struct repeat_f {
  std::string operator()(std::string_view s, int64_t n) const;
};
struct reverse_f {
  std::string operator()(std::string_view s) const;
};
struct starts_with_f {
  bool operator()(std::string_view s, std::string_view p) const { return s.substr(0, p.size()) == p; }
};
struct ends_with_f {
  bool operator()(std::string_view s, std::string_view p) const {
    return s.size() >= p.size() && s.substr(s.size() - p.size()) == p;
  }
};
struct contains_f {
  bool operator()(std::string_view s, std::string_view p) const {
    return s.find(p) != std::string_view::npos;
  }
};
struct strpos_f {
  int64_t operator()(std::string_view s, std::string_view p) const;
};
struct split_part_f {
  std::string operator()(std::string_view s, std::string_view d, int64_t i) const;
};
struct ascii_f {
  int32_t operator()(std::string_view s) const;
};
struct chr_f {
  std::string operator()(int32_t cp) const;
};
// TRIM(s, characters): mode 0 both sides, 1 leading, 2 trailing.
std::string trim_chars(std::string_view s, std::string_view chars, int mode);
struct trim_chars_f {
  std::string operator()(std::string_view s, std::string_view c) const { return trim_chars(s, c, 0); }
};
struct ltrim_chars_f {
  std::string operator()(std::string_view s, std::string_view c) const { return trim_chars(s, c, 1); }
};
struct rtrim_chars_f {
  std::string operator()(std::string_view s, std::string_view c) const { return trim_chars(s, c, 2); }
};
struct translate_f {
  std::string operator()(std::string_view s, std::string_view from, std::string_view to) const;
};
struct levenshtein_f {
  int64_t operator()(std::string_view a, std::string_view b) const;
};
struct damerau_levenshtein_f {
  int64_t operator()(std::string_view a, std::string_view b) const;
};
struct hamming_f {
  int64_t operator()(std::string_view a, std::string_view b) const;
};
struct jaccard_f {
  double operator()(std::string_view a, std::string_view b) const;
};
struct jaro_similarity_f {
  double operator()(std::string_view a, std::string_view b) const;
};
struct jaro_winkler_similarity_f {
  double operator()(std::string_view a, std::string_view b) const;
};
struct md5_f {
  std::string operator()(std::string_view s) const;
};
// BLOB (bytes held in a string). Its text: printable ASCII but ' " and \
// as is, other bytes as \xHH.
std::string blob_text(std::string_view b);
// Text with \xHH escapes to bytes; false if invalid (non-ASCII, a bad escape).
bool blob_parse(std::string_view s, std::string& out, std::string* err = nullptr);
struct blob_text_f {
  std::string operator()(std::string_view b) const { return blob_text(b); }
};
struct blob_parse_f {
  std::string operator()(std::string_view s) const;
};
struct try_blob_parse_f {
  std::optional<std::string> operator()(std::string_view s) const {
    std::string out;
    if (!blob_parse(s, out))
      return std::nullopt;
    return out;
  }
};
struct octet_length_f {
  int64_t operator()(std::string_view b) const { return int64_t(b.size()); }
};
struct blob_encode_f {
  std::string operator()(std::string_view s) const { return std::string(s); }
};
struct blob_decode_f {
  std::string operator()(std::string_view b) const;
};
struct blob_hex_f {
  std::string operator()(std::string_view b) const;
};
struct unhex_f {
  std::string operator()(std::string_view s) const;
};
struct to_base64_f {
  std::string operator()(std::string_view b) const;
};
struct from_base64_f {
  std::string operator()(std::string_view s) const;
};
struct sha1_f {
  std::string operator()(std::string_view s) const;
};
struct sha256_f {
  std::string operator()(std::string_view s) const;
};
bool glob_match(std::string_view s, std::string_view p);
struct glob_f {
  bool operator()(std::string_view s, std::string_view p) const { return glob_match(s, p); }
};
bool like_escape_match(std::string_view s, std::string_view p, std::string_view esc, bool ci);
struct like_escape_f {
  bool operator()(std::string_view s, std::string_view p, std::string_view e) const {
    return like_escape_match(s, p, e, false);
  }
};
struct ilike_escape_f {
  bool operator()(std::string_view s, std::string_view p, std::string_view e) const {
    return like_escape_match(s, p, e, true);
  }
};
// CONCAT_WS(sep, ...): NULL arguments are skipped; NULL if sep is NULL.
template <class R, class S, class... A> inline R concat_ws(const S& sep, const A&... a) {
  if (is_null(sep))
    return R{};
  std::string r;
  bool first = true;
  auto one = [&](const auto& x) {
    if (is_null(x))
      return;
    if (!first)
      r += val(sep);
    r += text_f{}(val(x));
    first = false;
  };
  (one(a), ...);
  return R(r);
}

// format('{}', ...) (fmtlib syntax) and printf('%d', ...): the arguments
// are collected into FmtArgs, then formatted out of line.
struct FmtArg {
  enum Kind { Int, Float, Str, Bool } kind;
  __int128 i = 0;
  double d = 0;
  std::string s;
};
template <class A> inline FmtArg fmt_arg(const A& a) {
  FmtArg f{FmtArg::Str};
  if constexpr (std::is_same_v<A, bool>) {
    f.kind = FmtArg::Bool;
    f.i = a;
    f.s = a ? "true" : "false";
  } else if constexpr (is_int_v<A>) {
    f.kind = FmtArg::Int;
    f.i = a;
    f.d = double(a);
    f.s = to_text(a);
  } else if constexpr (std::is_floating_point_v<A>) {
    f.kind = FmtArg::Float;
    f.d = a;
    f.s = to_text(double(a));
  } else if constexpr (is_dec_v<A>) {
    f.kind = FmtArg::Float;
    f.d = double(a);
    f.s = to_text(a);
  } else {
    f.s = text_f{}(a);
  }
  return f;
}
std::string format_fmt(std::string_view fmt, const std::vector<FmtArg>& args);
std::string format_printf(std::string_view fmt, const std::vector<FmtArg>& args);
struct format_f {
  template <class... A> std::string operator()(std::string_view f, const A&... a) const {
    return format_fmt(f, std::vector<FmtArg>{fmt_arg(a)...});
  }
};
struct printf_f {
  template <class... A> std::string operator()(std::string_view f, const A&... a) const {
    return format_printf(f, std::vector<FmtArg>{fmt_arg(a)...});
  }
};

// Regular expressions (std::regex, ECMAScript syntax, close to RE2
// for common patterns). Each call site owns a cache, so a constant pattern
// is compiled once.
struct RegexCache {
  std::string pattern, options;
  void* re = nullptr; // std::regex, kept out of this header
  bool global = false;
  const void* get(std::string_view pattern, std::string_view options);
};
bool regex_search(const void* re, std::string_view s);
bool regex_full(const void* re, std::string_view s);
std::string regex_replace(const void* re, std::string_view s, std::string_view rep, bool global);
std::string regex_extract(const void* re, std::string_view s, int64_t group);
struct regexp_matches_f {
  RegexCache* c;
  bool operator()(std::string_view s, std::string_view p, std::string_view o = "") const {
    return regex_search(c->get(p, o), s);
  }
};
struct regexp_full_match_f {
  RegexCache* c;
  bool operator()(std::string_view s, std::string_view p, std::string_view o = "") const {
    return regex_full(c->get(p, o), s);
  }
};
struct regexp_replace_f {
  RegexCache* c;
  std::string operator()(std::string_view s, std::string_view p, std::string_view r,
                         std::string_view o = "") const {
    const void* re = c->get(p, o);
    return regex_replace(re, s, r, c->global);
  }
};
struct regexp_extract_f {
  RegexCache* c;
  std::string operator()(std::string_view s, std::string_view p, int64_t g = 0) const {
    return regex_extract(c->get(p, ""), s, g);
  }
};

// --------------------------------------------------------- hashing & ordering

// IS NOT DISTINCT FROM: equality where NULL equals NULL.
template <class A, class B> inline bool not_distinct(const A& a, const B& b) {
  bool an = is_null(a), bn = is_null(b);
  if (an || bn)
    return an && bn;
  return val(a) == val(b);
}

struct Hash {
  template <class T> static size_t one(const T& x) {
    if constexpr (is_opt_v<T>) {
      return x ? one(*x) * 31 + 1 : 0x51ed27;
    } else if constexpr (std::is_same_v<T, __int128>) {
      uint64_t lo = uint64_t(x), hi = uint64_t(x >> 64);
      return std::hash<uint64_t>{}(lo ^ (hi * 0x9e3779b97f4a7c15ULL));
    } else {
      return std::hash<T>{}(x);
    }
  }
  template <class T> size_t operator()(const T& x) const { return one(x); }
  template <class... T> size_t operator()(const std::tuple<T...>& t) const {
    size_t h = 0xcbf29ce484222325ULL;
    std::apply(
        [&](const auto&... x) {
          ((h = (h ^ one(x)) * 0x100000001b3ULL), ...);
        },
        t);
    return h;
  }
};

template <class T> size_t nested_hash(const T& x) {
  size_t h = 0x9e3779b97f4a7c15ULL;
  if constexpr (is_struct<T>::value) {
    std::apply([&](const auto&... f) { ((h = (h ^ Hash::one(f)) * 0x100000001b3ULL), ...); }, x.t);
  } else {
    for (const auto& e : x) {
      if constexpr (is_map<T>::value)
        h = ((h ^ Hash::one(e.first)) * 0x100000001b3ULL ^ Hash::one(e.second)) * 0x100000001b3ULL;
      else
        h = (h ^ Hash::one(e)) * 0x100000001b3ULL;
    }
  }
  return h;
}
} // namespace castql
template <class E> struct std::hash<castql::List<E>> {
  size_t operator()(const castql::List<E>& x) const { return castql::nested_hash(x); }
};
template <class K, class V> struct std::hash<castql::Map<K, V>> {
  size_t operator()(const castql::Map<K, V>& x) const { return castql::nested_hash(x); }
};
template <class N, class... F> struct std::hash<castql::Struct<N, F...>> {
  size_t operator()(const castql::Struct<N, F...>& x) const { return castql::nested_hash(x); }
};
template <class N> struct std::hash<castql::Enum<N>> {
  size_t operator()(castql::Enum<N> x) const { return std::hash<uint32_t>{}(x.code); }
};
namespace castql {

// ------------------------------------------------------------ hash tables
//
// Flat hash tables: entries in a dense vector, in the order first inserted
// (iteration follows it, so it never depends on hash values), indexed by an
// open-addressing table (linear probing, at most half full) whose slots
// hold a 32-bit hash tag and the entry's number. Unlike std::unordered_map,
// growing moves entries: pointers into the table are valid until the next
// insertion.

inline uint64_t mix64(uint64_t x) {
  x ^= x >> 33;
  x *= 0xff51afd7ed558ccdULL;
  x ^= x >> 33;
  x *= 0xc4ceb9fe1a85ec53ULL;
  x ^= x >> 33;
  return x;
}

// (Booleans are kept in a struct: std::vector<bool> has no element pointers.)
struct BoolItem {
  bool v;
};

template <class Item, class Key, class KeyOf> class FlatTable {
  using Store = std::conditional_t<std::is_same_v<Item, bool>, BoolItem, Item>;
  static Item* ptr(Store* s) { return reinterpret_cast<Item*>(s); }
  static const Item* ptr(const Store* s) { return reinterpret_cast<const Item*>(s); }

public:
  using value_type = Item;
  using iterator = Item*;
  using const_iterator = const Item*;
  iterator begin() { return ptr(items_.data()); }
  iterator end() { return ptr(items_.data() + items_.size()); }
  const_iterator begin() const { return ptr(items_.data()); }
  const_iterator end() const { return ptr(items_.data() + items_.size()); }
  size_t size() const { return items_.size(); }
  bool empty() const { return items_.empty(); }
  void reserve(size_t n) {
    items_.reserve(n);
    hashes_.reserve(n);
    if (n * 2 > table_.size())
      rehash(std::bit_ceil(std::max<size_t>(16, n * 2)));
  }
  void swap(FlatTable& o) noexcept {
    items_.swap(o.items_);
    hashes_.swap(o.hashes_);
    table_.swap(o.table_);
    std::swap(mask_, o.mask_);
  }
  template <class K> iterator find(const K& k) {
    if (items_.empty())
      return end();
    uint64_t h = hash(k);
    for (size_t pos = h & mask_;; pos = (pos + 1) & mask_) {
      uint64_t s = table_[pos];
      if (!s)
        return end();
      if (uint32_t(s >> 32) == uint32_t(h >> 32) && KeyOf{}(begin()[uint32_t(s) - 1]) == k)
        return begin() + (uint32_t(s) - 1);
    }
  }
  template <class K> const_iterator find(const K& k) const { return const_cast<FlatTable*>(this)->find(k); }
  template <class K> size_t count(const K& k) const { return find(k) != end(); }
  // The hash of entry i.
  uint64_t hash_at(size_t i) const { return hashes_[i]; }
  // The hash a key is stored under, and lookups by it.
  template <class K> static uint64_t hash_of(const K& k) { return hash(k); }
  // Starts loading the slot where a key of hash h is looked up.
  void prefetch(uint64_t h) const {
    if (!table_.empty())
      __builtin_prefetch(&table_[h & mask_]);
  }
  template <class K> iterator find_hashed(uint64_t h, const K& k) {
    if (items_.empty())
      return end();
    for (size_t pos = h & mask_;; pos = (pos + 1) & mask_) {
      uint64_t s = table_[pos];
      if (!s)
        return end();
      if (uint32_t(s >> 32) == uint32_t(h >> 32) && KeyOf{}(begin()[uint32_t(s) - 1]) == k)
        return begin() + (uint32_t(s) - 1);
    }
  }
  // Moves item (of hash h) in if no entry equals it; else returns the equal
  // entry and leaves item alone.
  std::pair<iterator, bool> insert_item(uint64_t h, Item&& item) {
    return lookup_hashed(h, KeyOf{}(item), [&](auto& items) {
      items.push_back(typename std::decay_t<decltype(items)>::value_type{std::move(item)});
    });
  }

protected:
  template <class K> static uint64_t hash(const K& k) { return mix64(Hash{}(k)); }
  // The entry equal to k, or a new one made by make() (returns whether new).
  template <class K, class Make> std::pair<iterator, bool> lookup(const K& k, Make&& make) {
    return lookup_hashed(hash(k), k, make);
  }
  template <class K, class Make> std::pair<iterator, bool> lookup_hashed(uint64_t h, const K& k, Make&& make) {
    if ((items_.size() + 1) * 2 > table_.size())
      rehash(std::max<size_t>(16, table_.size() * 2));
    size_t pos = h & mask_;
    for (;; pos = (pos + 1) & mask_) {
      uint64_t s = table_[pos];
      if (!s)
        break;
      if (uint32_t(s >> 32) == uint32_t(h >> 32) && KeyOf{}(begin()[uint32_t(s) - 1]) == k)
        return {begin() + (uint32_t(s) - 1), false};
    }
    if (items_.size() >= UINT32_MAX - 1)
      fail("hash table too large");
    make(items_);
    hashes_.push_back(h);
    table_[pos] = (h >> 32 << 32) | items_.size();
    return {end() - 1, true};
  }

private:
  void rehash(size_t cap) {
    table_.assign(cap, 0);
    mask_ = cap - 1;
    for (size_t i = 0; i < hashes_.size(); ++i) {
      uint64_t h = hashes_[i];
      size_t pos = h & mask_;
      while (table_[pos])
        pos = (pos + 1) & mask_;
      table_[pos] = (h >> 32 << 32) | (i + 1);
    }
  }
  std::vector<Store> items_;
  std::vector<uint64_t> hashes_;
  std::vector<uint64_t> table_;
  size_t mask_ = 0;
};

struct PairKey {
  template <class P> const auto& operator()(const P& p) const { return p.first; }
};
struct SelfKey {
  template <class K> const K& operator()(const K& k) const { return k; }
};

template <class K, class V> class FlatMap : public FlatTable<std::pair<K, V>, K, PairKey> {
  using Base = FlatTable<std::pair<K, V>, K, PairKey>;

public:
  template <class KK, class... A> std::pair<typename Base::iterator, bool> try_emplace(KK&& k, A&&... a) {
    return this->lookup(k, [&](auto& items) {
      items.emplace_back(std::piecewise_construct, std::forward_as_tuple(std::forward<KK>(k)),
                         std::forward_as_tuple(std::forward<A>(a)...));
    });
  }
  template <class KK, class... A>
  std::pair<typename Base::iterator, bool> try_emplace_hashed(uint64_t h, KK&& k, A&&... a) {
    return this->lookup_hashed(h, k, [&](auto& items) {
      items.emplace_back(std::piecewise_construct, std::forward_as_tuple(std::forward<KK>(k)),
                         std::forward_as_tuple(std::forward<A>(a)...));
    });
  }
  V& operator[](const K& k) { return try_emplace(k).first->second; }
  V& operator[](K&& k) { return try_emplace(std::move(k)).first->second; }
};

template <class K> class FlatSet : public FlatTable<K, K, SelfKey> {
  using Base = FlatTable<K, K, SelfKey>;

public:
  std::pair<typename Base::iterator, bool> insert(const K& k) {
    return this->lookup(k, [&](auto& items) { items.push_back(typename std::decay_t<decltype(items)>::value_type{k}); });
  }
  std::pair<typename Base::iterator, bool> insert(K&& k) {
    return this->lookup(k, [&](auto& items) {
      items.push_back(typename std::decay_t<decltype(items)>::value_type{std::move(k)});
    });
  }
  template <class It> void insert(It first, It last) {
    for (; first != last; ++first)
      insert(*first);
  }
  template <class... A> std::pair<typename Base::iterator, bool> emplace(A&&... a) {
    return insert(K(std::forward<A>(a)...));
  }
};

// Merges per-thread hash tables (FlatMap or FlatSet) into one; parts are
// emptied. merge(into, from) combines an entry with an equal entry of a
// later thread. Returns the merged entries in the order first seen (thread
// 0's in its order, then thread 1's new ones, ...): what merging into
// parts[0] thread by thread gives, and each entry sees the threads' equal
// entries in thread order. Small inputs are merged that way, into
// *parts[0]; large ones in parallel, by partitions of the hash, into
// `store`.
template <class Table, class Merge>
std::vector<typename Table::value_type*> merge_tables(const std::vector<Table*>& parts, std::vector<Table>& store,
                                                      Merge&& merge) {
  using Item = typename Table::value_type;
  const size_t T = parts.size();
  size_t total = 0;
  for (auto* p : parts)
    total += p->size();
  std::vector<Item*> order;
  if (T <= 1 || threads() <= 1 || total < (size_t(1) << 16)) {
    Table& dst = *parts[0];
    for (size_t t = 1; t < T; ++t) {
      Table& src = *parts[t];
      for (size_t i = 0; i < src.size(); ++i) {
        Item& it = src.begin()[i];
        auto [d, fresh] = dst.insert_item(src.hash_at(i), std::move(it));
        if (!fresh)
          merge(*d, it);
      }
      Table().swap(src);
    }
    order.reserve(dst.size());
    for (Item& it : dst)
      order.push_back(&it);
    return order;
  }
  constexpr int LP = 6;
  constexpr size_t P = size_t(1) << LP;
  auto part_of = [](uint64_t h) { return size_t(h >> (64 - LP)); };
  // Each thread's entries by partition, and for each entry the index of
  // the merged entry it created (or none).
  constexpr uint32_t NONE = UINT32_MAX;
  std::vector<std::array<std::vector<uint32_t>, P>> idx(T);
  std::vector<std::vector<uint32_t>> made(T);
  parallel_for(T, threads(), [&](size_t t) {
    const Table& src = *parts[t];
    made[t].assign(src.size(), NONE);
    for (size_t i = 0; i < src.size(); ++i)
      idx[t][part_of(src.hash_at(i))].push_back(uint32_t(i));
  });
  store.clear();
  store.resize(P);
  parallel_for(P, threads(), [&](size_t p) {
    Table& dst = store[p];
    size_t est = 0;
    for (size_t t = 0; t < T; ++t)
      est = std::max(est, idx[t][p].size());
    dst.reserve(est);
    for (size_t t = 0; t < T; ++t) {
      Table& src = *parts[t];
      for (uint32_t i : idx[t][p]) {
        Item& it = src.begin()[i];
        auto [d, fresh] = dst.insert_item(src.hash_at(i), std::move(it));
        if (fresh)
          made[t][i] = uint32_t(d - dst.begin());
        else
          merge(*d, it);
      }
    }
  });
  // The order first seen: per thread, the entries it created, in its order.
  std::vector<size_t> off(T + 1, 0);
  parallel_for(T, threads(), [&](size_t t) {
    off[t + 1] = size_t(std::count_if(made[t].begin(), made[t].end(), [&](uint32_t m) { return m != NONE; }));
  });
  for (size_t t = 0; t < T; ++t)
    off[t + 1] += off[t];
  order.resize(off[T]);
  parallel_for(T, threads(), [&](size_t t) {
    Table& src = *parts[t];
    size_t pos = off[t];
    for (size_t i = 0; i < src.size(); ++i)
      if (made[t][i] != NONE)
        order[pos++] = store[part_of(src.hash_at(i))].begin() + made[t][i];
    Table().swap(src);
  });
  return order;
}

// Adaptive aggregation of many groups: a thread's table stops growing at
// agg_local_max() groups (beyond, it would no longer fit in cache; 32K,
// CASTQL_AGG_LOCAL_MAX overrides it for tests); rows of
// groups not in it then go to AGG_PARTS buffers by hash, with their
// position in the input (thread << 40 | row), and are aggregated by
// partition, in parallel, by merge_spilled.
template <size_t W, bool Exact, class T, class KeyF, class Less>
void key_sort(T* rows, size_t n, KeyF key, Less tie, size_t t);
template <class F> void parallel_ranges(size_t n, size_t t, F&& f);
size_t agg_local_max();
// Sorts pairs by their first member, stably, on all threads (in the runtime,
// compiled once: merge_spilled puts any kind of groups in order with it).
void sort_by_seq(std::pair<uint64_t, void*>* p, size_t n);
constexpr int AGG_LP = 8;
constexpr size_t AGG_PARTS = size_t(1) << AGG_LP;
inline size_t agg_part(uint64_t h) { return size_t(h >> (64 - AGG_LP)); }

// Merges per-thread tables (as merge_tables) plus the threads' buffered
// rows: per partition, thread by thread, the thread's entries of that
// partition, then drain(t, p, table) adds its buffered rows. seq(entry) is
// where an entry's group was first seen; the entries are returned in that
// order (the order merge_tables gives). Parts are emptied.
template <class Table, class Merge, class Drain, class Seq>
std::vector<typename Table::value_type*> merge_spilled(const std::vector<Table*>& parts, std::vector<Table>& store,
                                                       Merge&& merge, Drain&& drain, Seq&& seq) {
  using Item = typename Table::value_type;
  const size_t T = parts.size(), P = AGG_PARTS;
  std::vector<std::vector<std::vector<uint32_t>>> idx(T);
  parallel_for(T, threads(), [&](size_t t) {
    const Table& src = *parts[t];
    idx[t].resize(P);
    for (size_t i = 0; i < src.size(); ++i)
      idx[t][agg_part(src.hash_at(i))].push_back(uint32_t(i));
  });
  store.clear();
  store.resize(P);
  parallel_for(P, threads(), [&](size_t p) {
    Table& dst = store[p];
    for (size_t t = 0; t < T; ++t) {
      Table& src = *parts[t];
      for (uint32_t i : idx[t][p]) {
        Item& it = src.begin()[i];
        auto [d, fresh] = dst.insert_item(src.hash_at(i), std::move(it));
        if (!fresh)
          merge(*d, it);
      }
      drain(t, p, dst);
    }
  });
  parallel_for(T, threads(), [&](size_t t) { Table().swap(*parts[t]); });
  std::vector<size_t> off(P + 1, 0);
  for (size_t p = 0; p < P; ++p)
    off[p + 1] = off[p] + store[p].size();
  std::vector<std::pair<uint64_t, void*>> keyed(off[P]);
  parallel_for(P, threads(), [&](size_t p) {
    size_t pos = off[p];
    for (Item& it : store[p])
      keyed[pos++] = {uint64_t(seq(it)), &it};
  });
  sort_by_seq(keyed.data(), keyed.size());
  std::vector<Item*> order(keyed.size());
  parallel_ranges(keyed.size(), threads(), [&](size_t a, size_t e) {
    for (size_t i = a; i < e; ++i)
      order[i] = static_cast<Item*>(keyed[i].second);
  });
  return order;
}

// Rows by key for hash joins: each key's first row is stored in its table
// entry, further rows in a chain (kept in insertion order).
template <class K, class Row> class MultiMap {
public:
  struct Entry {
    Row row;
    uint32_t next = 0, last = 0; // chain links: 1 + index into extra_
  };
  void add(K&& k, Row&& row) {
    auto [it, fresh] = heads_.try_emplace(std::move(k));
    if (fresh) {
      it->second.row = std::move(row);
      return;
    }
    extra_.push_back(Entry{std::move(row)});
    uint32_t i = uint32_t(extra_.size());
    Entry& h = it->second;
    (h.last ? extra_[h.last - 1].next : h.next) = i;
    h.last = i;
  }
  // As add, for a key of hash h.
  void add_hashed(uint64_t h, K&& k, Row&& row) {
    auto [it, fresh] = heads_.try_emplace_hashed(h, std::move(k));
    if (fresh) {
      it->second.row = std::move(row);
      return;
    }
    extra_.push_back(Entry{std::move(row)});
    uint32_t i = uint32_t(extra_.size());
    Entry& e = it->second;
    (e.last ? extra_[e.last - 1].next : e.next) = i;
    e.last = i;
  }
  // The first entry for k, or nullptr; then next(e) until nullptr.
  template <class KK> Entry* find(const KK& k) {
    auto it = heads_.find(k);
    return it == heads_.end() ? nullptr : &it->second;
  }
  void prefetch(uint64_t h) const { heads_.prefetch(h); }
  template <class KK> Entry* find_hashed(uint64_t h, const KK& k) {
    auto it = heads_.find_hashed(h, k);
    return it == heads_.end() ? nullptr : &it->second;
  }
  Entry* next(Entry* e) { return e->next ? &extra_[e->next - 1] : nullptr; }
  // f(key, row) for every row: keys in insertion order, then each key's
  // rows in order.
  template <class F> void each(F&& f) {
    for (auto& [k, h] : heads_)
      for (Entry* e = &h; e; e = next(e))
        f(k, e->row);
  }
  size_t keys() const { return heads_.size(); }
  FlatMap<K, Entry>& heads() { return heads_; }
  void swap(MultiMap& o) noexcept {
    heads_.swap(o.heads_);
    extra_.swap(o.extra_);
  }

private:
  FlatMap<K, Entry> heads_;
  std::vector<Entry> extra_;
};

// The hash table of a join's build side, built in parallel: each thread
// puts its rows into buffers by the hash of their key (a Builder); then
// the partitions are built into one table each, in parallel, each from
// the threads' rows in thread order (so each key's rows stay in input
// order). Small builds go into one table. Probes look in the partition of
// their key's hash.
template <class K, class Row> class JoinTable {
public:
  using Map = MultiMap<K, Row>;
  using Entry = typename Map::Entry;
  struct alignas(128) Builder {
    struct Item {
      uint64_t h;
      K key;
      Row row;
    };
    std::vector<std::vector<Item>> buf;
    void add(K&& k, Row&& row) {
      if (buf.empty())
        buf.resize(AGG_PARTS);
      uint64_t h = FlatMap<K, Entry>::hash_of(k);
      buf[agg_part(h)].push_back(Item{h, std::move(k), std::move(row)});
    }
  };
  struct Cursor {
    Map* m;
    Entry* e;
    void next() { e = m->next(e); }
  };
  explicit JoinTable(std::vector<Builder>& parts) {
    size_t n = 0;
    for (auto& b : parts)
      for (auto& v : b.buf)
        n += v.size();
    lp_ = n >= (size_t(1) << 16) ? AGG_LP : 0;
    maps_.resize(size_t(1) << lp_);
    auto fill = [&](size_t from, size_t to, Map& m) {
      for (auto& b : parts) {
        if (b.buf.empty())
          continue;
        for (size_t p = from; p < to; ++p)
          for (auto& it : b.buf[p])
            m.add_hashed(it.h, std::move(it.key), std::move(it.row));
      }
    };
    if (lp_ == 0)
      fill(0, AGG_PARTS, maps_[0]);
    else
      parallel_for(AGG_PARTS, threads(), [&](size_t p) { fill(p, p + 1, maps_[p]); });
    parallel_for(parts.size(), threads(), [&](size_t t) { parts[t] = Builder(); });
  }
  template <class KK> Cursor seek(const KK& k) { return seek_hashed(FlatMap<K, Entry>::hash_of(k), k); }
  template <class KK> static uint64_t hash_of(const KK& k) { return FlatMap<K, Entry>::hash_of(k); }
  // Starts loading where a key of hash h is looked up (see seek_hashed).
  void prefetch(uint64_t h) const { maps_[lp_ ? h >> (64 - lp_) : 0].prefetch(h); }
  template <class KK> Cursor seek_hashed(uint64_t h, const KK& k) {
    Map& m = maps_[lp_ ? h >> (64 - lp_) : 0];
    return {&m, m.find_hashed(h, k)};
  }

private:
  int lp_ = 0;
  std::vector<Map> maps_;
};

// Merges per-thread join tables into part 0: each key's rows in thread
// order.
template <class K, class Row> void merge_parts(std::vector<MultiMap<K, Row>>& parts) {
  for (size_t t = 1; t < parts.size(); ++t) {
    parts[t].each([&](const K& k, Row& row) { parts[0].add(K(k), std::move(row)); });
    MultiMap<K, Row>().swap(parts[t]);
  }
}



// ------------------------------------------------------- normalized keys
//
// Sort keys encoded as unsigned 64-bit words whose order is the SQL order,
// so a sort compares small fixed-size entries instead of rows.

// Appends x's order-preserving encoding (inverted for DESC): one word, two
// for 128-bit values, an 8-byte prefix for text (not exact), none for
// intervals (not exact).
template <class T> inline void norm_val(const T& x, uint64_t*& o, bool desc) {
  auto put = [&](uint64_t w) { *o++ = desc ? ~w : w; };
  constexpr uint64_t SIGN = uint64_t(1) << 63;
  if constexpr (std::is_same_v<T, bool>) {
    put(x ? 1 : 0);
  } else if constexpr (std::is_same_v<T, __int128>) {
    put(uint64_t(x >> 64) ^ SIGN);
    put(uint64_t(x));
  } else if constexpr (std::is_same_v<T, unsigned __int128>) {
    put(uint64_t(x >> 64));
    put(uint64_t(x));
  } else if constexpr (std::is_integral_v<T> && std::is_signed_v<T>) {
    put(uint64_t(int64_t(x)) ^ SIGN);
  } else if constexpr (std::is_integral_v<T>) {
    put(uint64_t(x));
  } else if constexpr (std::is_same_v<T, double>) {
    double d = x == 0 ? 0.0 : (std::isnan(x) ? std::numeric_limits<double>::quiet_NaN() : x);
    uint64_t b = std::bit_cast<uint64_t>(d);
    put(b & SIGN ? ~b : b | SIGN);
  } else if constexpr (std::is_same_v<T, Date>) {
    put(uint64_t(int64_t(x.days)) ^ SIGN);
  } else if constexpr (std::is_same_v<T, Time> || std::is_same_v<T, Timestamp> ||
                       std::is_same_v<T, TimestampTz>) {
    put(uint64_t(x.micros) ^ SIGN);
  } else if constexpr (is_dec_v<T>) {
    norm_val(x.v, o, desc);
  } else if constexpr (std::is_same_v<T, std::string>) {
    uint64_t w = 0;
    for (size_t i = 0; i < 8; ++i)
      w = w << 8 | (i < x.size() ? uint8_t(x[i]) : 0);
    put(w);
  }
}
// One ORDER BY key: a NULL-placement word for nullable keys, then the value.
template <bool Desc, bool NullsFirst, class T> inline void key_put(const T& x, uint64_t*& o) {
  if constexpr (is_opt_v<T>) {
    *o++ = x.has_value() == NullsFirst ? 1 : 0;
    if (x)
      norm_val(*x, o, Desc);
    else
      norm_val(typename T::value_type{}, o, false);
  } else {
    norm_val(x, o, Desc);
  }
}

template <size_t W> struct NKey {
  uint64_t k[W];
  uint32_t idx;
};

// Uninitialized storage for n elements, first touched by the threads that
// fill it (no sequential zeroing).
template <class T> struct RawBuf {
  T* p;
  size_t n;
  explicit RawBuf(size_t n_) : p(std::allocator<T>().allocate(n_)), n(n_) {}
  ~RawBuf() { std::allocator<T>().deallocate(p, n); }
  RawBuf(const RawBuf&) = delete;
  RawBuf& operator=(const RawBuf&) = delete;
  T& operator[](size_t i) { return p[i]; }
};

// Runs f(begin, end) over [0, n) split into t contiguous ranges (or
// f(thread, begin, end)).
template <class F> void parallel_ranges(size_t n, size_t t, F&& f) {
  t = std::max<size_t>(1, std::min(t, n));
  parallel(t, [&](size_t i) {
    if constexpr (std::is_invocable_v<F&, size_t, size_t, size_t>)
      f(i, n * i / t, n * (i + 1) / t);
    else
      f(n * i / t, n * (i + 1) / t);
  });
}

// AND and OR of each key word over some keys: the bits that differ.
template <size_t W> struct KeyBits {
  uint64_t all[W], any[W];
  KeyBits() {
    for (size_t w = 0; w < W; ++w) {
      all[w] = ~uint64_t(0);
      any[w] = 0;
    }
  }
  void add(const uint64_t* k) {
    for (size_t w = 0; w < W; ++w) {
      all[w] &= k[w];
      any[w] |= k[w];
    }
  }
  void add(const KeyBits& o) {
    for (size_t w = 0; w < W; ++w) {
      all[w] &= o.all[w];
      any[w] |= o.any[w];
    }
  }
};

// The single-threaded radix sort for small ranges: 8-bit digits, counts
// on the stack, std::sort below 64 keys.
template <size_t W, class Less>
void radix_sort_small(NKey<W>* src, NKey<W>* dst, size_t n, const KeyBits<W>& bits, bool to_dst, Less& less) {
  size_t dw = W;
  int shift = 0;
  for (size_t w = 0; w < W && dw == W; ++w)
    if (uint64_t diff = bits.all[w] ^ bits.any[w]) {
      dw = w;
      shift = std::max(0, 63 - std::countl_zero(diff) - 7);
    }
  if (n <= 64 || dw == W) {
    std::sort(src, src + n, less);
    if (to_dst)
      std::copy(src, src + n, dst);
    return;
  }
  size_t cnt[257] = {};
  for (size_t r = 0; r < n; ++r)
    ++cnt[(src[r].k[dw] >> shift & 0xff) + 1];
  for (size_t d = 0; d < 256; ++d)
    cnt[d + 1] += cnt[d];
  size_t starts[257];
  std::copy(cnt, cnt + 257, starts);
  KeyBits<W> bb[256];
  for (size_t r = 0; r < n; ++r) {
    size_t d = src[r].k[dw] >> shift & 0xff;
    bb[d].add(src[r].k);
    dst[cnt[d]++] = src[r];
  }
  for (size_t d = 0; d < 256; ++d)
    if (size_t sz = starts[d + 1] - starts[d])
      radix_sort_small(dst + starts[d], src + starts[d], sz, bb[d], !to_dst, less);
}

// MSD radix sort of normalized keys [src, src + n) on `t` threads, leaving
// the result in dst if to_dst, else in src (the other is scratch). `bits`
// tells which bits differ: the keys are partitioned into 2048 buckets on
// the 11 highest of them (gathering each bucket's bits on the way), then
// each bucket is sorted the same way, in parallel, down to buckets small
// enough for std::sort.
template <size_t W, class Less>
void radix_sort_keys(NKey<W>* src, NKey<W>* dst, size_t n, const KeyBits<W>& bits, bool to_dst,
                     Less& less, size_t t) {
  using K = NKey<W>;
  constexpr size_t B = 2048, SMALL = 1 << 16;
  size_t dw = W;
  int shift = 0;
  for (size_t w = 0; w < W && dw == W; ++w)
    if (uint64_t diff = bits.all[w] ^ bits.any[w]) {
      dw = w;
      shift = std::max(0, 63 - std::countl_zero(diff) - 10);
    }
  t = std::max<size_t>(1, std::min(t, n / 65536));
  if (n <= SMALL && dw != W) {
    radix_sort_small(src, dst, n, bits, to_dst, less);
    return;
  }
  if (dw == W) { // all words equal: the tie comparison and index decide
    parallel_sort_runs(src, src + n, less, t, [&](K* x, K* e) { std::sort(x, e, less); });
    if (to_dst)
      parallel_ranges(n, t, [&](size_t x, size_t e) { std::copy(src + x, src + e, dst + x); });
    return;
  }
  auto digit = [&](const K& x) { return size_t(x.k[dw] >> shift) & (B - 1); };
  std::vector<std::vector<size_t>> cnt(t, std::vector<size_t>(B, 0));
  parallel(t, [&](size_t i) {
    for (size_t r = n * i / t, e = n * (i + 1) / t; r < e; ++r)
      ++cnt[i][digit(src[r])];
  });
  std::vector<size_t> starts(B + 1);
  size_t pos = 0;
  for (size_t d = 0; d < B; ++d) {
    starts[d] = pos;
    for (size_t i = 0; i < t; ++i) {
      size_t c = cnt[i][d];
      cnt[i][d] = pos;
      pos += c;
    }
  }
  starts[B] = n;
  std::vector<std::vector<KeyBits<W>>> tb(t);
  parallel(t, [&](size_t i) {
    tb[i].resize(B);
    for (size_t r = n * i / t, e = n * (i + 1) / t; r < e; ++r) {
      size_t d = digit(src[r]);
      tb[i][d].add(src[r].k);
      dst[cnt[i][d]++] = src[r];
    }
  });
  std::vector<KeyBits<W>> bb(B);
  for (size_t d = 0; d < B; ++d)
    for (size_t i = 0; i < t; ++i)
      bb[d].add(tb[i][d]);
  // The buckets are in dst now. Buckets bigger than a thread's share use
  // all threads, one at a time; the others go to the threads one each.
  std::vector<size_t> small;
  for (size_t d = 0; d < B; ++d) {
    size_t sz = starts[d + 1] - starts[d];
    if (t > 1 && sz > n / t)
      radix_sort_keys(dst + starts[d], src + starts[d], sz, bb[d], !to_dst, less, t);
    else if (sz > 0)
      small.push_back(d);
  }
  parallel_for(small.size(), t, [&](size_t i) {
    size_t d = small[i], sz = starts[d + 1] - starts[d];
    radix_sort_keys(dst + starts[d], src + starts[d], sz, bb[d], !to_dst, less, 1);
  });
}

// MSD radix sort of the rows themselves, for small trivially copyable rows:
// the digits are computed from the typed fields as needed (key is inlined
// into the generated code), so there is no key array and no gather. The
// result is in dst if to_dst, else in src; stable.
template <size_t W, class T, class KeyF, class Less>
void row_radix_sort(T* src, T* dst, size_t n, const KeyBits<W>& bits, bool to_dst, KeyF& key,
                    Less& less, size_t t) {
  constexpr size_t SMALL = 1 << 16;
  const int db = n <= SMALL ? 8 : 11;
  size_t dw = W;
  int shift = 0;
  for (size_t w = 0; w < W && dw == W; ++w)
    if (uint64_t diff = bits.all[w] ^ bits.any[w]) {
      dw = w;
      shift = std::max(0, 63 - std::countl_zero(diff) - (db - 1));
    }
  if (n <= 32 || dw == W) {
    if (n <= 32) { // insertion sort (stable, no allocation)
      for (size_t i = 1; i < n; ++i)
        if (less(src[i], src[i - 1])) {
          T x = src[i];
          size_t j = i;
          do
            src[j] = src[j - 1];
          while (--j > 0 && less(x, src[j - 1]));
          src[j] = x;
        }
    } else {
      parallel_sort_runs(src, src + n, less, std::max<size_t>(1, std::min(t, n / 65536)),
                         [&](T* x, T* e) { std::stable_sort(x, e, less); });
    }
    if (to_dst)
      std::copy(src, src + n, dst);
    return;
  }
  const size_t B = size_t(1) << db, M = B - 1;
  auto digit_of = [&](const T& r, uint64_t* k) {
    key(r, k);
    return size_t(k[dw] >> shift) & M;
  };
  t = std::max<size_t>(1, std::min(t, n / 65536));
  if (t == 1) {
    std::vector<size_t> cnt(B + 1, 0);
    uint64_t k[W];
    for (size_t r = 0; r < n; ++r)
      ++cnt[digit_of(src[r], k) + 1];
    for (size_t d = 0; d < B; ++d)
      cnt[d + 1] += cnt[d];
    std::vector<size_t> starts(cnt);
    std::vector<KeyBits<W>> bb(B);
    for (size_t r = 0; r < n; ++r) {
      size_t d = digit_of(src[r], k);
      bb[d].add(k);
      dst[cnt[d]++] = src[r];
    }
    for (size_t d = 0; d < B; ++d)
      if (size_t sz = starts[d + 1] - starts[d])
        row_radix_sort<W>(dst + starts[d], src + starts[d], sz, bb[d], !to_dst, key, less, 1);
    return;
  }
  std::vector<std::vector<size_t>> cnt(t, std::vector<size_t>(B, 0));
  parallel(t, [&](size_t i) {
    uint64_t k[W];
    for (size_t r = n * i / t, e = n * (i + 1) / t; r < e; ++r)
      ++cnt[i][digit_of(src[r], k)];
  });
  std::vector<size_t> starts(B + 1);
  size_t pos = 0;
  for (size_t d = 0; d < B; ++d) {
    starts[d] = pos;
    for (size_t i = 0; i < t; ++i) {
      size_t c = cnt[i][d];
      cnt[i][d] = pos;
      pos += c;
    }
  }
  starts[B] = n;
  std::vector<std::vector<KeyBits<W>>> tb(t);
  parallel(t, [&](size_t i) {
    tb[i].resize(B);
    uint64_t k[W];
    for (size_t r = n * i / t, e = n * (i + 1) / t; r < e; ++r) {
      size_t d = digit_of(src[r], k);
      tb[i][d].add(k);
      dst[cnt[i][d]++] = src[r];
    }
  });
  std::vector<KeyBits<W>> bb(B);
  for (size_t d = 0; d < B; ++d)
    for (size_t i = 0; i < t; ++i)
      bb[d].add(tb[i][d]);
  std::vector<size_t> small;
  for (size_t d = 0; d < B; ++d) {
    size_t sz = starts[d + 1] - starts[d];
    if (sz > n / t)
      row_radix_sort<W>(dst + starts[d], src + starts[d], sz, bb[d], !to_dst, key, less, t);
    else if (sz > 0)
      small.push_back(d);
  }
  parallel_for(small.size(), t, [&](size_t i) {
    size_t d = small[i], sz = starts[d + 1] - starts[d];
    row_radix_sort<W>(dst + starts[d], src + starts[d], sz, bb[d], !to_dst, key, less, 1);
  });
}

// The order of exact keys: the words, then the index. It depends on nothing
// but W, so the radix sorts of the usual widths are compiled once, in the
// runtime.
template <size_t W> struct KeyLess {
  bool operator()(const NKey<W>& a, const NKey<W>& b) const {
    for (size_t i = 0; i < W; ++i)
      if (a.k[i] != b.k[i])
        return a.k[i] < b.k[i];
    return a.idx < b.idx;
  }
};
#define CASTQL_RADIX_SORT_KEYS(W)                                                                  \
  template void radix_sort_keys<W, KeyLess<W>>(NKey<W>*, NKey<W>*, size_t, const KeyBits<W>&, bool, \
                                               KeyLess<W>&, size_t);
extern CASTQL_RADIX_SORT_KEYS(1)
extern CASTQL_RADIX_SORT_KEYS(2)
extern CASTQL_RADIX_SORT_KEYS(3)
extern CASTQL_RADIX_SORT_KEYS(4)

// Stable sort of [rows, rows + n) by normalized keys: key(row, out) writes W
// words. Exact: the words decide; otherwise words that tie are decided by
// tie (the full comparison). Equal rows keep their order (the index breaks
// ties), so the result is std::stable_sort(tie)'s.
template <size_t W, bool Exact, class T, class KeyF, class Less>
void key_sort(T* rows, size_t n, KeyF key, Less tie, size_t t) {
  if (n < 2)
    return;
  if constexpr (std::is_trivially_copyable_v<T> && sizeof(T) <= 64) {
    // Small plain rows: moving them costs no more than moving keys, and
    // saves building the keys and gathering the rows afterwards.
    const size_t kt = std::max<size_t>(1, std::min(t, n / 4096));
    std::vector<KeyBits<W>> kb(kt);
    parallel(kt, [&](size_t i) {
      uint64_t k[W];
      for (size_t r = n * i / kt, e = n * (i + 1) / kt; r < e; ++r) {
        key(rows[r], k);
        kb[i].add(k);
      }
    });
    for (size_t i = 1; i < kt; ++i)
      kb[0].add(kb[i]);
    RawBuf<T> tmp(n);
    row_radix_sort<W>(rows, tmp.p, n, kb[0], false, key, tie, t);
    return;
  }
  if (n >= UINT32_MAX) {
    parallel_stable_sort(rows, rows + n, tie, t);
    return;
  }
  using K = NKey<W>;
  RawBuf<K> ks(n), scratch(n);
  const size_t kt = std::max<size_t>(1, std::min(t, n / 4096));
  std::vector<KeyBits<W>> kb(kt);
  parallel(kt, [&](size_t i) {
    for (size_t r = n * i / kt, e = n * (i + 1) / kt; r < e; ++r) {
      uint64_t* o = ks[r].k;
      key(rows[r], o);
      ks[r].idx = uint32_t(r);
      kb[i].add(ks[r].k);
    }
  });
  for (size_t i = 1; i < kt; ++i)
    kb[0].add(kb[i]);
  if constexpr (Exact) {
    KeyLess<W> less;
    radix_sort_keys(ks.p, scratch.p, n, kb[0], false, less, t);
  } else {
    auto less = [&](const K& a, const K& b) {
      for (size_t i = 0; i < W; ++i)
        if (a.k[i] != b.k[i])
          return a.k[i] < b.k[i];
      if (tie(rows[a.idx], rows[b.idx]))
        return true;
      if (tie(rows[b.idx], rows[a.idx]))
        return false;
      return a.idx < b.idx;
    };
    radix_sort_keys(ks.p, scratch.p, n, kb[0], false, less, t);
  }
  // Rows in key order.
  RawBuf<T> tmp(n);
  parallel_ranges(n, t, [&](size_t a, size_t e) {
    for (size_t r = a; r < e; ++r)
      new (&tmp[r]) T(std::move(rows[ks[r].idx]));
  });
  parallel_ranges(n, t, [&](size_t a, size_t e) {
    for (size_t r = a; r < e; ++r) {
      rows[r] = std::move(tmp[r]);
      tmp[r].~T();
    }
  });
}

// A fixed number of rows, constructed in place by the threads that fill it
// (std::vector would construct them first, on one thread).
template <class T> class Rows {
public:
  Rows() = default;
  ~Rows() { reset(); }
  Rows(Rows&& o) noexcept : p_(o.p_), n_(o.n_) { o.p_ = nullptr, o.n_ = 0; }
  Rows& operator=(Rows&& o) noexcept {
    if (this != &o) {
      reset();
      p_ = o.p_, n_ = o.n_;
      o.p_ = nullptr, o.n_ = 0;
    }
    return *this;
  }
  Rows(const Rows&) = delete;
  Rows& operator=(const Rows&) = delete;
  // Storage for n rows, which the caller constructs (placement new).
  void allocate(size_t n) {
    reset();
    p_ = std::allocator<T>().allocate(n ? n : 1);
    n_ = n;
  }
  T& operator[](size_t i) { return p_[i]; }
  const T& operator[](size_t i) const { return p_[i]; }
  size_t size() const { return n_; }
  bool empty() const { return n_ == 0; }
  T* data() { return p_; }
  T* begin() { return p_; }
  T* end() { return p_ + n_; }
  const T* begin() const { return p_; }
  const T* end() const { return p_ + n_; }

private:
  void reset() {
    if (!p_)
      return;
    if constexpr (!std::is_trivially_destructible_v<T>)
      for (size_t i = 0; i < n_; ++i)
        p_[i].~T();
    std::allocator<T>().deallocate(p_, n_ ? n_ : 1);
    p_ = nullptr;
    n_ = 0;
  }
  T* p_ = nullptr;
  size_t n_ = 0;
};

// Per-thread row buffers seen as one sequence: f(row, index) for the rows
// with index in [a, e), in order.
template <class T, class F>
void for_rows(std::vector<Local<T>>& parts, const std::vector<size_t>& off, size_t a, size_t e, F&& f) {
  size_t p = size_t(std::upper_bound(off.begin(), off.end(), a) - off.begin()) - 1;
  for (size_t r = a; r < e; ++p)
    for (size_t j = r - off[p]; j < parts[p].size() && r < e; ++j, ++r)
      f(parts[p][j], r);
}
// Where each part starts in the sequence, plus the total.
template <class T> std::vector<size_t> part_offsets(const std::vector<Local<T>>& parts) {
  std::vector<size_t> off{0};
  for (const auto& p : parts)
    off.push_back(off.back() + p.size());
  return off;
}

// Moves per-thread row buffers, in order, into out (in parallel).
template <class T> void concat_rows(std::vector<Local<T>>& parts, Rows<T>& out) {
  auto off = part_offsets(parts);
  const size_t n = off.back(), t = threads_for(n, sizeof(T));
  out.allocate(n);
  parallel(t, [&](size_t i) {
    for_rows(parts, off, n * i / t, n * (i + 1) / t, [&](T& row, size_t r) { new (&out[r]) T(std::move(row)); });
  });
  for (auto& p : parts)
    std::vector<T>().swap(p);
}

// A stable sort by normalized keys (as key_sort), callable on a range,
// f(first, last, threads), or on per-thread row buffers, sort_parts.
template <size_t W, bool Exact, class KeyF, class Less> struct KeySorter {
  KeyF key;
  Less less;
  template <class T> void operator()(T* a, T* b, size_t t) { key_sort<W, Exact>(a, size_t(b - a), key, less, t); }

  // Sorts the rows of the parts, in order, into out (and empties the
  // parts). Small plain rows go straight from the parts into their buckets
  // of the first radix pass, without being concatenated first.
  template <class T> void sort_parts(std::vector<Local<T>>& parts, Rows<T>& out) {
    size_t n = 0;
    for (const auto& p : parts)
      n += p.size();
    const size_t t = threads_for(n, sizeof(T));
    if constexpr (std::is_trivially_copyable_v<T> && sizeof(T) <= 64) {
      if (n >= (size_t(1) << 16) && n < UINT32_MAX && sort_scatter(parts, out, n, t))
        return;
    }
    concat_rows(parts, out);
    (*this)(out.data(), out.data() + n, t);
  }

private:
  // The first pass of row_radix_sort, reading from the parts: false (and
  // nothing done) if the keys are all equal.
  template <class T> bool sort_scatter(std::vector<Local<T>>& parts, Rows<T>& out, size_t n, size_t t) {
    // Chunks of the parts, in order (a part may hold most of the rows).
    struct Chunk {
      T* p;
      size_t n;
    };
    std::vector<Chunk> chunks;
    const size_t cs = std::max<size_t>(size_t(1) << 16, n / (4 * t) + 1);
    for (auto& p : parts)
      for (size_t i = 0; i < p.size(); i += cs)
        chunks.push_back(Chunk{p.data() + i, std::min(cs, p.size() - i)});
    const size_t nc = chunks.size();
    std::vector<KeyBits<W>> kb(nc);
    parallel_for(nc, t, [&](size_t c) {
      uint64_t k[W];
      for (size_t r = 0; r < chunks[c].n; ++r) {
        key(chunks[c].p[r], k);
        kb[c].add(k);
      }
    });
    for (size_t c = 1; c < nc; ++c)
      kb[0].add(kb[c]);
    constexpr int db = 11;
    size_t dw = W;
    int shift = 0;
    for (size_t w = 0; w < W && dw == W; ++w)
      if (uint64_t diff = kb[0].all[w] ^ kb[0].any[w]) {
        dw = w;
        shift = std::max(0, 63 - std::countl_zero(diff) - (db - 1));
      }
    if (dw == W)
      return false;
    const size_t B = size_t(1) << db, M = B - 1;
    auto digit_of = [&](const T& r, uint64_t* k) {
      key(r, k);
      return size_t(k[dw] >> shift) & M;
    };
    std::vector<std::vector<size_t>> cnt(nc);
    parallel_for(nc, t, [&](size_t c) {
      cnt[c].assign(B, 0);
      uint64_t k[W];
      for (size_t r = 0; r < chunks[c].n; ++r)
        ++cnt[c][digit_of(chunks[c].p[r], k)];
    });
    std::vector<size_t> starts(B + 1);
    size_t pos = 0;
    for (size_t d = 0; d < B; ++d) {
      starts[d] = pos;
      for (size_t c = 0; c < nc; ++c) {
        size_t x = cnt[c][d];
        cnt[c][d] = pos;
        pos += x;
      }
    }
    starts[B] = n;
    out.allocate(n);
    T* dst = out.data();
    std::vector<std::vector<KeyBits<W>>> tb(nc);
    parallel_for(nc, t, [&](size_t c) {
      tb[c].resize(B);
      uint64_t k[W];
      auto& cc = cnt[c];
      for (size_t r = 0; r < chunks[c].n; ++r) {
        const T& row = chunks[c].p[r];
        size_t d = digit_of(row, k);
        tb[c][d].add(k);
        std::memcpy(static_cast<void*>(dst + cc[d]++), &row, sizeof(T));
      }
    });
    parallel_for(parts.size(), t, [&](size_t p) { std::vector<T>().swap(parts[p]); });
    std::vector<KeyBits<W>> bb(B);
    for (size_t d = 0; d < B; ++d)
      for (size_t c = 0; c < nc; ++c)
        bb[d].add(tb[c][d]);
    // The buckets, sorted in place (with scratch space): big ones on all
    // threads, one after the other, the others in parallel.
    RawBuf<T> tmp(n);
    std::vector<size_t> small;
    for (size_t d = 0; d < B; ++d) {
      size_t sz = starts[d + 1] - starts[d];
      if (t > 1 && sz > n / t)
        row_radix_sort<W>(dst + starts[d], tmp.p + starts[d], sz, bb[d], false, key, less, t);
      else if (sz > 0)
        small.push_back(d);
    }
    parallel_for(small.size(), t, [&](size_t i) {
      size_t d = small[i], sz = starts[d + 1] - starts[d];
      row_radix_sort<W>(dst + starts[d], tmp.p + starts[d], sz, bb[d], false, key, less, 1);
    });
    return true;
  }
};
template <size_t W, bool Exact, class KeyF, class Less> KeySorter<W, Exact, KeyF, Less> key_sorter(KeyF key, Less less) {
  return {key, less};
}
// The same for rows without normalized keys (by comparison).
template <class Less> struct CmpSorter {
  Less less;
  template <class T> void operator()(T* a, T* b, size_t t) { parallel_stable_sort(a, b, less, t); }
  template <class T> void sort_parts(std::vector<Local<T>>& parts, Rows<T>& out) {
    concat_rows(parts, out);
    (*this)(out.data(), out.data() + out.size(), threads_for(out.size(), sizeof(T)));
  }
};
template <class Less> CmpSorter<Less> cmp_sorter(Less less) { return {less}; }

// Moves per-thread row buffers into out, grouped into contiguous partitions
// of equal key(row): partitions in the order of their keys (by cmpk, a
// three-way comparison), each keeping its rows in input order -- what a
// stable sort by the key gives. Returns where each partition starts, plus
// the row count.
template <class T, class KeyF, class CmpF>
std::vector<size_t> partition_rows(std::vector<Local<T>>& parts, Rows<T>& out, KeyF key, CmpF cmpk) {
  using K = decltype(key(std::declval<const T&>()));
  auto off = part_offsets(parts);
  const size_t n = off.back();
  if (n >= UINT32_MAX)
    fail("too many rows for a window");
  const size_t t = threads_for(n, sizeof(T));
  std::vector<size_t> b(t + 1);
  for (size_t i = 0; i <= t; ++i)
    b[i] = n * i / t;
  // Partition ids per thread, in the order keys are first seen.
  RawBuf<uint32_t> pid(n ? n : 1);
  std::vector<std::vector<K>> keys(t);
  parallel(t, [&](size_t i) {
    FlatMap<K, uint32_t> ids;
    for_rows(parts, off, b[i], b[i + 1], [&](const T& row, size_t r) {
      auto [it, fresh] = ids.try_emplace(key(row), uint32_t(keys[i].size()));
      if (fresh)
        keys[i].push_back(it->first);
      pid[r] = it->second;
    });
  });
  // Global ids, then ranks in key order (keys equal by cmpk share one).
  // (Global id = entry number: the table keeps insertion order.)
  FlatMap<K, uint32_t> gids;
  std::vector<std::vector<uint32_t>> to_g(t);
  for (size_t i = 0; i < t; ++i)
    for (const K& k : keys[i])
      to_g[i].push_back(gids.try_emplace(k, uint32_t(gids.size())).first->second);
  std::vector<const K*> gkeys;
  for (const auto& e : gids)
    gkeys.push_back(&e.first);
  std::vector<uint32_t> order(gkeys.size());
  for (uint32_t g = 0; g < order.size(); ++g)
    order[g] = g;
  std::stable_sort(order.begin(), order.end(),
                   [&](uint32_t x, uint32_t y) { return cmpk(*gkeys[x], *gkeys[y]) < 0; });
  std::vector<uint32_t> rank(gkeys.size());
  uint32_t nr = 0;
  for (size_t j = 0, first = 0; j < order.size(); ++j) {
    if (j > 0 && cmpk(*gkeys[order[first]], *gkeys[order[j]]) != 0) {
      ++nr;
      first = j;
    }
    rank[order[j]] = nr;
  }
  if (!order.empty())
    ++nr;
  // Stable scatter by rank: per-thread counts when they fit, so threads
  // write disjoint slots in input order.
  std::vector<size_t> starts(size_t(nr) + 1, 0);
  out.allocate(n);
  const size_t st = size_t(nr) * t <= n ? t : 1;
  std::vector<std::vector<size_t>> cnt(st, std::vector<size_t>(nr, 0));
  parallel(t, [&](size_t i) {
    for (size_t r = b[i]; r < b[i + 1]; ++r) {
      pid[r] = rank[to_g[i][pid[r]]];
      if (st > 1)
        ++cnt[i][pid[r]];
    }
  });
  if (st == 1)
    for (size_t r = 0; r < n; ++r)
      ++cnt[0][pid[r]];
  size_t pos = 0;
  for (uint32_t p = 0; p < nr; ++p) {
    starts[p] = pos;
    for (size_t i = 0; i < st; ++i) {
      size_t c = cnt[i][p];
      cnt[i][p] = pos;
      pos += c;
    }
  }
  starts[nr] = n;
  auto scatter = [&](size_t i) {
    for_rows(parts, off, b[i], b[i + 1], [&](T& row, size_t r) { new (&out[cnt[i][pid[r]]++]) T(std::move(row)); });
  };
  if (st > 1) {
    parallel(t, scatter);
  } else {
    b.assign({0, n});
    scatter(0);
  }
  for (auto& p : parts)
    std::vector<T>().swap(p);
  return starts;
}

// A thread's rows for a window, collected with their partition: pid[r] is
// row r's partition among the thread's keys (numbered in the order first
// seen), cnt the rows per such partition. (Hashing while collecting saves
// passes over the rows; see partition_collected.)
// A thread's rows for a window, each with the id of its partition (in
// the order first seen), kept in chunks (never copied as they grow).
template <class K, class T> struct alignas(128) PartRows {
  struct Item {
    uint32_t pid;
    T row;
  };
  static constexpr size_t CHUNK = size_t(1) << 14;
  std::vector<std::vector<Item>> chunks;
  size_t n = 0;
  FlatMap<K, uint32_t> ids;
  std::vector<size_t> cnt;
  template <class KK> void add(KK&& key, T&& row) {
    auto [it, fresh] = ids.try_emplace(std::forward<KK>(key), uint32_t(cnt.size()));
    if (fresh)
      cnt.push_back(0);
    ++cnt[it->second];
    if (chunks.empty() || chunks.back().size() == CHUNK) {
      chunks.emplace_back();
      chunks.back().reserve(CHUNK);
    }
    chunks.back().push_back(Item{it->second, std::move(row)});
    ++n;
  }
};

// partition_rows for rows collected as PartRows: the same result, with
// one parallel scatter pass over the rows.
template <class K, class T, class CmpF>
std::vector<size_t> partition_collected(std::vector<PartRows<K, T>>& parts, Rows<T>& out, CmpF cmpk) {
  const size_t T_ = parts.size();
  size_t n = 0;
  for (auto& p : parts)
    n += p.n;
  if (n >= UINT32_MAX)
    fail("too many rows for a window");
  // Global ids in the order first seen, then ranks in key order (keys
  // equal by cmpk share one).
  FlatMap<K, uint32_t> gids;
  std::vector<std::vector<uint32_t>> to_g(T_);
  for (size_t i = 0; i < T_; ++i)
    for (auto& e : parts[i].ids)
      to_g[i].push_back(gids.try_emplace(e.first, uint32_t(gids.size())).first->second);
  std::vector<const K*> gkeys;
  for (const auto& e : gids)
    gkeys.push_back(&e.first);
  std::vector<uint32_t> order(gkeys.size());
  for (uint32_t g = 0; g < order.size(); ++g)
    order[g] = g;
  std::stable_sort(order.begin(), order.end(),
                   [&](uint32_t x, uint32_t y) { return cmpk(*gkeys[x], *gkeys[y]) < 0; });
  std::vector<uint32_t> rank(gkeys.size());
  uint32_t nr = 0;
  for (size_t j = 0, first = 0; j < order.size(); ++j) {
    if (j > 0 && cmpk(*gkeys[order[first]], *gkeys[order[j]]) != 0) {
      ++nr;
      first = j;
    }
    rank[order[j]] = nr;
  }
  if (!order.empty())
    ++nr;
  // Where each thread's rows of each of its partitions go: partitions in
  // rank order, each with the threads' rows in thread order.
  std::vector<size_t> starts(size_t(nr) + 1, 0);
  for (size_t i = 0; i < T_; ++i)
    for (size_t l = 0; l < parts[i].cnt.size(); ++l)
      starts[rank[to_g[i][l]] + 1] += parts[i].cnt[l];
  for (uint32_t p = 0; p < nr; ++p)
    starts[p + 1] += starts[p];
  std::vector<size_t> cur(starts.begin(), starts.end() - 1);
  std::vector<std::vector<size_t>> at(T_);
  for (size_t i = 0; i < T_; ++i) {
    at[i].resize(parts[i].cnt.size());
    for (size_t l = 0; l < parts[i].cnt.size(); ++l) {
      size_t& c = cur[rank[to_g[i][l]]];
      at[i][l] = c;
      c += parts[i].cnt[l];
    }
  }
  out.allocate(n);
  parallel_for(T_, threads(), [&](size_t i) {
    auto& p = parts[i];
    auto& a = at[i];
    for (auto& ch : p.chunks) {
      for (auto& it : ch)
        new (&out[a[it.pid]++]) T(std::move(it.row));
      std::vector<typename PartRows<K, T>::Item>().swap(ch);
    }
    p = PartRows<K, T>();
  });
  return starts;
}

// Stable-sorts each partition [starts[p], starts[p + 1]) of v: partitions
// too big for one thread with big_sort(first, last, threads), the others
// in parallel (each with big_sort on one thread, or, if small, with
// std::stable_sort).
template <class V, class Less, class BigSort>
void sort_partitions(V& v, const std::vector<size_t>& starts, Less less, BigSort big_sort) {
  using T = std::remove_reference_t<decltype(v[0])>;
  const size_t np = starts.size() - 1, t = threads_for(v.size(), sizeof(T));
  const size_t big = t > 1 ? v.size() / t : SIZE_MAX;
  std::vector<size_t> small;
  for (size_t p = 0; p < np; ++p) {
    size_t sz = starts[p + 1] - starts[p];
    if (sz > big)
      big_sort(v.data() + starts[p], v.data() + starts[p + 1], t);
    else
      small.push_back(p);
  }
  parallel_for(small.size(), t, [&](size_t i) {
    size_t p = small[i];
    if (starts[p + 1] - starts[p] >= 1024)
      big_sort(v.data() + starts[p], v.data() + starts[p + 1], size_t(1));
    else
      std::stable_sort(v.begin() + ptrdiff_t(starts[p]), v.begin() + ptrdiff_t(starts[p + 1]), less);
  });
}

// The n-th (from 1) row of the window frame [fs, fe), counting from its
// end if !fwd, among the rows r with ok(r), leaving out the rows [xs, xe)
// that EXCLUDE removes (except row `keep`); SIZE_MAX if there is none.
template <class Ok>
inline size_t frame_pick(size_t fs, size_t fe, size_t xs, size_t xe, size_t keep, int64_t n, bool fwd, Ok ok) {
  auto out = [&](size_t r) { return r >= xs && r < xe && r != keep; };
  if (fwd) {
    for (size_t r = fs; r < fe; ++r)
      if (!out(r) && ok(r) && --n == 0)
        return r;
  } else {
    for (size_t r = fe; r-- > fs;)
      if (!out(r) && ok(r) && --n == 0)
        return r;
  }
  return SIZE_MAX;
}

// Calls eval(ps, pe, t) for each partition [starts[p], starts[p + 1]) of
// n rows of `row_size` bytes: partitions too big for one thread one after
// the other, each on t threads; the others in parallel, on one thread each.
template <class Eval> void for_partitions(const std::vector<size_t>& starts, size_t n, size_t row_size, Eval eval) {
  const size_t np = starts.size() - 1, t = threads_for(n, row_size);
  const size_t big = t > 1 ? n / t : SIZE_MAX;
  std::vector<size_t> small;
  for (size_t p = 0; p < np; ++p) {
    if (starts[p + 1] - starts[p] > big)
      eval(starts[p], starts[p + 1], t);
    else
      small.push_back(p);
  }
  parallel_for(small.size(), t, [&](size_t i) { eval(starts[small[i]], starts[small[i] + 1], size_t(1)); });
}

// The peer groups of rows [ps, pe): for each row i, pstart[i - ps] and
// pend[i - ps] are the bounds of the run of rows around it with
// same(i) (row i equal to row i - 1) true. On t threads.
template <class Same>
void peer_groups(size_t ps, size_t pe, size_t* pstart, size_t* pend, Same same, size_t t) {
  const size_t sz = pe - ps;
  t = std::max<size_t>(1, std::min(t, sz / 4096));
  auto lo = [&](size_t c) { return ps + sz * c / t; };
  // Each chunk on its own, as if its first row started a group.
  parallel(t, [&](size_t c) {
    for (size_t i = lo(c), e = lo(c + 1); i < e; ++i)
      pstart[i - ps] = (i > lo(c) && same(i)) ? pstart[i - 1 - ps] : i;
  });
  if (t > 1) {
    // Where the first group of each chunk really starts.
    std::vector<size_t> real(t);
    for (size_t c = 0; c < t; ++c) {
      size_t b = lo(c);
      real[c] = b;
      if (c > 0 && b < lo(c + 1) && same(b))
        real[c] = pstart[b - 1 - ps];  // already fixed
      if (real[c] != b)
        for (size_t i = b, e = lo(c + 1); i < e && pstart[i - ps] == b; ++i)
          pstart[i - ps] = real[c];
    }
  }
  parallel(t, [&](size_t c) {
    for (size_t i = lo(c + 1); i-- > lo(c);)
      pend[i - ps] = (i + 1 < lo(c + 1) && pstart[i + 1 - ps] == pstart[i - ps]) ? pend[i + 1 - ps] : i + 1;
  });
  if (t > 1) {
    for (size_t c = t - 1; c-- > 0;) {
      size_t e = lo(c + 1);
      if (e < pe && e > lo(c) && pstart[e - ps] == pstart[e - 1 - ps]) {
        size_t real = pend[e - ps];  // already fixed
        for (size_t i = e; i-- > lo(c) && pend[i - ps] == e;)
          pend[i - ps] = real;
      }
    }
  }
}

// Compares two values for ORDER BY; returns <0, 0, >0. NULL placement is
// absolute (not reversed by DESC).
template <class A, class B>
inline int cmp(const A& a, const B& b, bool desc, bool nulls_first) {
  bool an = is_null(a), bn = is_null(b);
  if (an || bn) {
    if (an && bn)
      return 0;
    return an == nulls_first ? -1 : 1;
  }
  const auto& x = val(a);
  const auto& y = val(b);
  int c = x < y ? -1 : (y < x ? 1 : 0);
  return desc ? -c : c;
}

// ----------------------------------------------------------------- CSV reader

// The files of glob patterns (`*`, `?`, `[..]`, `**`), sorted; a pattern
// that matches nothing is an error, a path without wildcards is kept.
std::vector<std::string> expand_glob(std::string_view pattern);
std::vector<std::string> source_files(std::initializer_list<const char*> patterns);
// A file to open: the path itself, or for a URL (http, https, s3, gs) a
// copy downloaded with the curl program into memory (once per run).
// Also decompresses a gzip or zstd file (by its extension, or as
// `compression` says: "gzip", "zstd", "none"), into memory.
const std::string& local_file(const std::string& f, const char* compression = "auto");
// The rows of `sql` run by DuckDB on the database file `db` (read-only),
// as a temporary Parquet file (removed when the program ends); DuckDB's
// library is loaded when needed (CASTQL_LIBDUCKDB names it).
const std::string& duckdb_export(const char* db, const char* sql);
// A connection string with `${NAME}` replaced by environment variable NAME
// (which must be set) and `$$` by `$`: what castqlc read with env_var().
const std::string& env_text(const char* tmpl);
// Runs SQL statements on the DuckDB database file `db` (opened for writing;
// created if missing), with DuckDB's library, in one transaction, after
// dropping the tables or views `drops` (schema, name) if they exist.
void duckdb_execute(const char* db, const std::vector<std::pair<std::string, std::string>>& drops,
                    const std::string& sql);
// The raw (percent-decoded) value of Hive partition `key` (a `key=value`
// directory) in `path`; nullopt if absent or __HIVE_DEFAULT_PARTITION__.
std::optional<std::string> hive_raw(std::string_view path, std::string_view key);
template <class T> T hive_value(std::string_view path, std::string_view key) {
  std::optional<std::string> raw = hive_raw(path, key);
  if (!raw) {
    if constexpr (is_opt_v<T>)
      return T{};
    else
      fail(std::string(path) + ": no Hive partition \"" + std::string(key) + "\"");
  }
  unopt_t<T> v{};
  if constexpr (std::is_same_v<unopt_t<T>, std::string>) {
    v = std::move(*raw);
  } else if (!parse_value(*raw, v)) {
    fail(std::string(path) + ": Hive partition value \"" + *raw + "\" of \"" + std::string(key) +
         "\" does not match its type");
  }
  return T{std::move(v)};
}
// The decompressed contents of `path` ("gzip" or "zstd") in an anonymous
// file; returns its path.
std::string decompress_file(const std::string& path, const std::string& kind);
// The compression of a path by its extension: "gzip", "zstd" or "".
std::string_view compression_of(std::string_view path);
// An anonymous file in memory (or an unlinked temporary file), and a path
// that opens it for the rest of the run.
int anon_file(const char* name);
std::string fd_path(int fd);
// A sheet of an Excel workbook as CSV text (in an anonymous file; returns
// its path): columns c0..c1 (0-based) of rows r0.. (to r1 if not 0, or to
// the first empty row), with a header line. `types` has a letter per
// column: N (DOUBLE), V (VARCHAR), B (BOOLEAN), D (DATE), T (TIMESTAMP),
// saying how numbers are written (dates are Excel serial numbers).
std::string xlsx_csv(const char* path, const char* sheet, uint32_t c0, uint32_t c1, uint32_t r0,
                     uint32_t r1, bool stop_at_empty, const char* types);

// read_csv options.
struct CsvOpts {
  char delim = ',';
  char quote = '"';
  char escape = '"';
  bool header = true;
  size_t skip = 0;   // lines before the header
  char comment = 0;  // lines starting with it are skipped
  std::vector<std::string_view> nulls; // values read as NULL (besides "")
};

class CsvReader {
public:
  explicit CsvReader(const char* path, CsvOpts opts = {});
  // Part `part` of `base` (after base.split()): reads the records starting
  // in that part. Shares base's data.
  CsvReader(CsvReader& base, size_t part);
  ~CsvReader();
  CsvReader(const CsvReader&) = delete;
  CsvReader& operator=(const CsvReader&) = delete;

  // Splits the records into at most `n` parts of at least min_part_bytes()
  // at record boundaries (quoted line breaks respected); returns the number.
  size_t split(size_t n);
  // After the parts were read: fails if a part's records ran into the next
  // part (unbalanced quotes made the split points wrong).
  void check_split() const;

  // Index of a header column; fails if it does not exist. Only the columns
  // up to the last one asked for are split out of each record.
  size_t column(std::string_view name);
  bool has_column(std::string_view name) const;
  // The column at position i (no header, or `columns=`).
  size_t column_at(size_t i, const char*) {
    want_ = std::max(want_, i + 1);
    return i;
  }

  // About how many records are left (from the bytes left and the length
  // of the next lines), to size buffers.
  size_t estimate_rows() const;
  // Parses the next record into fields(); returns false at end of input.
  // Quoted fields are unescaped in place, so no allocation happens per row.
  bool next();

  template <class T> T get(size_t i, const char* col) const {
    if (i >= fields_.size())
      missing(col);
    std::string_view s = fields_[i];
    if constexpr (is_opt<T>::value) {
      if (s.empty() || is_null_str(s))
        return T{};
      return T{parse<typename is_opt<T>::inner>(s, col)};
    } else {
      return parse<T>(s, col);
    }
  }

private:
  bool next_fast();
  bool is_null_str(std::string_view s) const {
    for (std::string_view n : opts_.nulls)
      if (s == n)
        return true;
    return false;
  }
  size_t line() const;
  [[noreturn]] void invalid(std::string_view s, const char* col) const;
  [[noreturn]] void missing(const char* col) const;
  template <class T> T parse(std::string_view s, const char* col) const {
    T out{};
    bool ok = true;
    if constexpr (std::is_same_v<T, std::string>)
      out = std::string(s);
    else
      ok = parse_value(s, out);
    if (!ok)
      invalid(s, col);
    return out;
  }

  std::string path_;
  CsvOpts opts_;
  // Parts (in the base reader): start of each, and where each part's last
  // record ended.
  std::vector<size_t> starts_;
  mutable std::vector<size_t> ends_;
  // In a part: its base, number, start and end.
  CsvReader* base_ = nullptr;
  size_t part_ = 0, start_ = 0, end_ = SIZE_MAX;
  std::unique_ptr<Speculative> spec_;
  // The file: a private writable mapping, or (for pipes and the like) a
  // heap copy in `owned_`.
  char* data_ = nullptr;
  size_t size_ = 0;
  bool mapped_ = false;
  std::string owned_;
  size_t pos_ = 0;
  size_t line_ = 0;
  // Fields split out of each record (the header: all).
  size_t want_ = SIZE_MAX;
  std::vector<std::string_view> fields_;
  std::vector<std::string_view> header_;
};

// ----------------------------------------------------------------- CSV writer

// Writes CSV text into blocks through a raw pointer. Every field is
// followed by a ','; end() turns the row's last one into the newline. A
// row is never split between blocks. A file writer writes each block when
// full; a memory writer (a part of a parallel output) keeps them.
class CsvWriter {
public:
  explicit CsvWriter(const char* path);
  // A writer buffering in memory (a part of a parallel output).
  CsvWriter() : path_("<memory>"), f_(nullptr), memory_(true) { new_block(0); }
  ~CsvWriter() { close(); }
  // Writes the text buffered by memory writer `o` (whole rows).
  void absorb(CsvWriter& o);

  template <class T>
    requires(is_int_v<T>)
  void field(T v) {
    room(48);
    if constexpr (sizeof(T) > 8) {
      std::string s = i128_text(v);
      std::memcpy(p_, s.data(), s.size());
      p_ += s.size();
    } else {
      p_ = std::to_chars(p_, p_ + 24, v).ptr;
    }
    *p_++ = ',';
  }
  void field(double v) {
    room(64);
    p_ += format_double(v, p_, 62);
    *p_++ = ',';
  }
  void field(bool v) {
    room(8);
    std::memcpy(p_, v ? "true," : "false,", v ? 5 : 6);
    p_ += v ? 5 : 6;
  }
  void field(std::string_view v);
  void field(const std::string& v) { field(std::string_view(v)); }
  template <class T>
    requires(is_dec_v<T> || std::is_same_v<T, Date> || std::is_same_v<T, Timestamp> ||
             std::is_same_v<T, TimestampTz> || std::is_same_v<T, Time> || std::is_same_v<T, TimeTz> ||
             std::is_same_v<T, Interval>)
  void field(const T& v) {
    put_raw(to_text(v));
  }
  template <class T> void field(const std::optional<T>& v) {
    if (v) {
      field(*v);
    } else {
      room(1);
      *p_++ = ',';
    }
  }
  template <class T>
    requires(is_nested_v<T>)
  void field(const T& v) {
    field(std::string_view(to_text(v)));
  }
  void end() {
    // A lone NULL would be a blank line, which readers skip: quote it.
    if (p_ - row_ == 1) {
      room(4);
      std::memcpy(p_ - 1, "\"\"", 2);
      p_ += 2;
    }
    p_[-1] = '\n';
    row_ = p_;
    if (lim_ - p_ < 4096)
      next_block(0);
  }
  void close();

private:
  static constexpr size_t BLOCK = size_t(1) << 18;
  struct Block {
    std::unique_ptr<char[]> data;
    size_t size;
  };
  void room(size_t n) {
    if (size_t(lim_ - p_) < n) [[unlikely]]
      next_block(n);
  }
  void put_raw(std::string_view s) {
    room(s.size() + 1);
    std::memcpy(p_, s.data(), s.size());
    p_ += s.size();
    *p_++ = ',';
  }
  // Finishes the current block's whole rows and starts another with room
  // for the current row and n more bytes.
  void next_block(size_t n);
  void new_block(size_t n);
  void write(const char* d, size_t n);
  std::string path_;
  FILE* f_;
  bool memory_ = false;
  std::vector<Block> done_;
  std::unique_ptr<char[]> cur_;
  char* p_ = nullptr;   // where the next byte goes
  char* row_ = nullptr; // where the current row starts
  char* lim_ = nullptr;
};

// ------------------------------------------------------------------ Parquet
//
// The reader decodes the needed columns of one row group at a time into
// per-row slots; get() reads the current row's slot. The writer buffers a
// row group (PLAIN encoding, uncompressed) and writes it as one page per
// column. Both live in castql_io.cpp.

namespace pq {
// Physical types, as numbered by the format.
enum Phys : uint8_t { BOOLEAN = 0, INT32 = 1, INT64 = 2, INT96 = 3, FLOAT = 4, DOUBLE = 5, BYTE_ARRAY = 6, FIXED = 7 };
// How a column's stored values are to be read.
enum class Kind : uint8_t { Plain, Unsigned, Date, Decimal, Timestamp, Time, Interval, Uuid };
enum class Unit : uint8_t { Millis, Micros, Nanos };

struct Column {
  std::string name;
  Phys phys = INT32;
  Kind kind = Kind::Plain;
  Unit unit = Unit::Micros;
  int32_t type_len = 0;
  int32_t scale = 0;
  bool optional = false;
  bool nested = false;
  // A leaf of a nested column: its maximum levels, and the levels of the
  // current row group (values are then dense: only the non-NULL ones).
  int16_t max_def = 0, max_rep = 0;
  std::vector<uint8_t> defs, reps;
  // A nested top-level column: its index in the reader's nests_.
  int32_t nest = -1;
  // Decoded values of the current row group: numbers (FLOAT and DOUBLE as
  // double bits, INT96 as microseconds) or bytes, plus validity.
  std::vector<int64_t> num;
  // Or, zero-copy: the values of a single PLAIN, uncompressed page without
  // NULLs, read in place from the file (INT32 or INT64/DOUBLE; raw_w is 4
  // or 8).
  const char* raw = nullptr;
  uint8_t raw_w = 0;
  int64_t n(size_t r) const {
    if (raw) {
      if (raw_w == 8) {
        int64_t v;
        std::memcpy(&v, raw + r * 8, 8);
        return v;
      }
      int32_t v;
      std::memcpy(&v, raw + r * 4, 4);
      return kind == Kind::Unsigned ? int64_t(uint32_t(v)) : int64_t(v);
    }
    return num[r];
  }
  std::vector<std::string_view> str;
  std::vector<uint8_t> valid;
  // Buffers the views in `str` may point into.
  std::vector<std::unique_ptr<char[]>> arena;
};

inline int64_t unit_micros(int64_t v, Unit u) {
  switch (u) {
  case Unit::Millis:
    return v * 1000;
  case Unit::Nanos:
    return v >= 0 ? v / 1000 : -((-v + 999) / 1000);
  default:
    return v;
  }
}
// A big-endian two's complement integer of up to 16 bytes.
inline __int128 be_int(std::string_view s) {
  unsigned __int128 v = (!s.empty() && (s[0] & 0x80)) ? ~(unsigned __int128)0 : 0;
  for (unsigned char c : s)
    v = (v << 8) | c;
  return __int128(v);
}
std::string uuid_text(std::string_view raw);

// A node of a nested column's schema, normalized (LIST and MAP
// backward-compatibility rules applied).
struct Node {
  enum Kind : uint8_t { Leaf, List, Struct, Map } kind = Leaf;
  bool opt = false; // OPTIONAL: may be NULL
  int16_t def = 0;  // definition level when present
  int16_t rdef = 0; // LIST/MAP: definition level when it has an element
  int16_t rep = 0;  // LIST/MAP: repetition level of its later elements
  uint32_t leaf0 = 0, nleaf = 0; // its leaves (in the column's leaf order)
  std::vector<Node> kids; // LIST: element; MAP: key[, value]; STRUCT: fields
};
} // namespace pq

// ------------------------------------------------------------------ JSON

// The JSON type is JSON text in a std::string. These functions read
// it as yyjson (in DuckDB) does: trailing commas and NaN/Infinity are
// allowed, numbers out of range are kept as written.
namespace json {
inline const char* ws(const char* p, const char* e) {
  while (p < e && (*p == ' ' || *p == '\n' || *p == '\t' || *p == '\r'))
    ++p;
  return p;
}
// The number or literal token at p; p moves past it.
inline std::string_view token(const char*& p, const char* e) {
  const char* s = p;
  while (p < e && !(*p == ',' || *p == ']' || *p == '}' || *p == ':' || *p == ' ' || *p == '\n' ||
                    *p == '\t' || *p == '\r'))
    ++p;
  return {s, size_t(p - s)};
}
// The end of the value at p (nullptr if it is malformed); not validating.
const char* skip(const char* p, const char* e);
// The string at p (unescaped); p moves past it.
std::string str(const char*& p, const char* e);
// Appends s as a JSON string ("...", escaped).
void put_string(std::string& out, std::string_view s);
// A double as written in JSON: 0.1, 100.0, 1e21, NaN, Infinity.
std::string fmt_double(double v);
// The value at p as compact JSON text; p moves past.
std::string raw(const char*& p, const char* e);
// The byte offset of the first error in s, or npos if it is one value.
size_t invalid_at(std::string_view s);
inline bool valid(std::string_view s) { return invalid_at(s) == std::string_view::npos; }
// s without surrounding whitespace; fails if it is not one JSON value.
std::string_view check(std::string_view s);
std::string minify(std::string_view v);
std::string pretty(std::string_view v);
// json_type: OBJECT ARRAY VARCHAR BOOLEAN NULL UBIGINT BIGINT DOUBLE.
const char* type_of(std::string_view v);

struct Seg {
  enum Kind : uint8_t { Key, Index, FromEnd, AnyKey, AnyIndex, Pointer, Descend } k;
  std::string key;
  int64_t i = 0;
};
struct Path {
  std::vector<Seg> segs;
  // Wildcards: it selects a list of values.
  bool multi = false;
};
// `$.a.b[0]` (JSONPath), `/a/0` (JSON Pointer), or a key.
Path parse_path(std::string_view p);
// The path of the last call per thread (paths are mostly constants).
const Path& cached_path(std::string_view p);
// Appends the values at segs[from..] of v (trimmed views into v).
void select(std::string_view v, const std::vector<Seg>& segs, size_t from,
            std::vector<std::string_view>& out);
std::optional<std::string_view> find(std::string_view doc, const Path& p);
std::optional<std::string_view> find_index(std::string_view doc, int64_t i);
// The text a JSON value has as a VARCHAR (->>): strings unquoted, null NULL.
std::optional<std::string> as_text(std::string_view v);
bool contains(std::string_view hay, std::string_view needle);
std::string merge_patch(std::string_view a, std::string_view b);

// Per node of a type (pre-order), as in JsonReader::column.
template <class T> constexpr size_t node_count() {
  using U = unopt_t<T>;
  if constexpr (is_list<U>::value) {
    return 1 + node_count<typename U::value_type>();
  } else if constexpr (is_map<U>::value) {
    using P = typename decltype(U::v)::value_type;
    return 1 + node_count<typename P::first_type>() + node_count<typename P::second_type>();
  } else if constexpr (is_struct<U>::value) {
    return []<class... F>(std::tuple<F...>*) { return (size_t(1) + ... + node_count<F>()); }(
        static_cast<decltype(U::t)*>(nullptr));
  } else {
    return 1;
  }
}

// The value at p as T; p moves past it. `nodes`: per node, 'j' if it holds
// JSON text. `bad(what)` reports an error and does not return.
// The formats that digits in `nodes` name (set by JsonReader).
inline thread_local const std::vector<std::string>* strp_fmts = nullptr;
// A DATE or TIMESTAMP read with a strptime format (an offset read by %z
// gives UTC).
template <class T> bool strp_read(std::string_view s, const std::string& f, T& out) {
  Timestamp t;
  StrpZone z;
  if (!strptime_parse(s, f, t, &z))
    return false;
  if (z.has_off)
    t = Timestamp(t.micros - z.off * MICROS_PER_SEC);
  if constexpr (std::is_same_v<T, Date>)
    out = Date{int32_t(ts_days(t))};
  else if constexpr (std::is_same_v<T, Timestamp>)
    out = t;
  else
    out = z.has_off ? TimestampTz(t.micros) : from_local(t);
  return true;
}
template <class T, class Bad> T get(const char*& p, const char* e, const char* nodes, const Bad& bad) {
  p = ws(p, e);
  if (p >= e)
    bad("unexpected end of the JSON text");
  const bool null = *p == 'n';
  if constexpr (is_opt_v<T>) {
    if (null) {
      token(p, e);
      return T{};
    }
    return T{get<typename is_opt<T>::inner>(p, e, nodes, bad)};
  } else {
    if (null)
      bad("unexpected null");
    const bool js = *nodes == 'j';
    const char* next = nodes[0] ? nodes + 1 : nodes;
    if constexpr (is_list<T>::value) {
      if (*p != '[')
        bad("expected a JSON array");
      T out;
      p = ws(p + 1, e);
      if (p < e && *p == ']') {
        ++p;
        return out;
      }
      for (;;) {
        out.v.push_back(get<typename T::value_type>(p, e, next, bad));
        p = ws(p, e);
        if (p < e && *p == ',') {
          p = ws(p + 1, e);
          if (p < e && *p == ']') {
            ++p;
            return out;
          }
        } else if (p < e && *p == ']') {
          ++p;
          return out;
        } else {
          bad("expected , or ] in a JSON array");
        }
      }
    } else if constexpr (is_map<T>::value || is_struct<T>::value) {
      if (*p != '{')
        bad("expected a JSON object");
      T out;
      p = ws(p + 1, e);
      if (p < e && *p == '}') {
        ++p;
        return out;
      }
      for (;;) {
        p = ws(p, e);
        if (p >= e || *p != '"')
          bad("expected a key in a JSON object");
        std::string k = str(p, e);
        p = ws(p, e);
        if (p >= e || *p != ':')
          bad("expected : in a JSON object");
        ++p;
        if constexpr (is_map<T>::value) {
          using P = typename decltype(out.v)::value_type;
          typename P::first_type key{};
          if constexpr (std::is_same_v<typename P::first_type, std::string>)
            key = std::move(k);
          else if (!parse_value(k, key))
            bad("invalid MAP key");
          auto v = get<typename P::second_type>(p, e, next + node_count<typename P::first_type>(), bad);
          out.v.emplace_back(std::move(key), std::move(v));
        } else {
          constexpr size_t N = std::tuple_size_v<decltype(out.t)>;
          bool found = false;
          [&]<size_t... I>(std::index_sequence<I...>) {
            size_t off = 0;
            (
                [&] {
                  using F = std::tuple_element_t<I, decltype(out.t)>;
                  if (!found && T::names::names[I] == k) {
                    std::get<I>(out.t) = get<F>(p, e, next + off, bad);
                    found = true;
                  }
                  off += node_count<F>();
                }(),
                ...);
          }(std::make_index_sequence<N>{});
          if (!found) {
            const char* q = skip(p, e);
            if (!q)
              bad("invalid JSON");
            p = q;
          }
        }
        p = ws(p, e);
        if (p < e && *p == ',') {
          p = ws(p + 1, e);
          if (p < e && *p == '}') {
            ++p;
            return out;
          }
        } else if (p < e && *p == '}') {
          ++p;
          return out;
        } else {
          bad("expected , or } in a JSON object");
        }
      }
    } else if constexpr (std::is_same_v<T, std::string>) {
      if (js || *p != '"')
        return raw(p, e);
      return str(p, e);
    } else {
      T out{};
      bool ok;
      if (*p == '"') {
        std::string s = str(p, e);
        if constexpr (std::is_same_v<T, Date> || std::is_same_v<T, Timestamp> || std::is_same_v<T, TimestampTz>) {
          if (*nodes >= '0' && *nodes <= '9' && strp_fmts && size_t(*nodes - '0') < strp_fmts->size()) {
            if (!strp_read(s, (*strp_fmts)[*nodes - '0'], out))
              bad(("could not parse \"" + s + "\" with format \"" + (*strp_fmts)[*nodes - '0'] + "\"").c_str());
            return out;
          }
        }
        ok = parse_value(s, out);
      } else {
        std::string_view t = token(p, e);
        if constexpr (std::is_same_v<T, double>) {
          ok = parse_value(t, out);
          if (!ok && !t.empty() && (t[0] == '-' || (t[0] >= '0' && t[0] <= '9'))) {
            // Out of range: an infinity.
            out = std::strtod(std::string(t).c_str(), nullptr);
            ok = true;
          }
        } else {
          ok = parse_value(t, out);
          if constexpr (is_dec_v<T> || is_int_v<T>) {
            // Exponent notation (1e3): through a double.
            if (!ok && t.find_first_of("eE") != std::string_view::npos) {
              char* end = nullptr;
              const std::string ts(t);
              const double d = std::strtod(ts.c_str(), &end);
              if (end == ts.c_str() + ts.size()) {
                if constexpr (is_dec_v<T>)
                  out = cast_dec_f<38, dec_scale<T>(), false>{}(d);
                else
                  out = cast_f<T>{}(d);
                ok = true;
              }
            }
          }
        }
      }
      if (!ok)
        bad("a JSON value does not match the type");
      return out;
    }
  }
}

// Appends v as JSON (to_json); `nodes` as in get().
template <class T> void put(std::string& out, const T& v, const char* nodes) {
  if constexpr (is_opt_v<T>) {
    if (!v)
      out += "null";
    else
      put(out, *v, nodes);
  } else {
    const char* next = nodes[0] ? nodes + 1 : nodes;
    if constexpr (is_list<T>::value) {
      out += '[';
      bool first = true;
      for (const auto& x : v) {
        if (!first)
          out += ',';
        first = false;
        put(out, x, next);
      }
      out += ']';
    } else if constexpr (is_map<T>::value) {
      using P = typename decltype(v.v)::value_type;
      out += '{';
      bool first = true;
      for (const auto& [k, x] : v) {
        if (!first)
          out += ',';
        first = false;
        put_string(out, to_text(k));
        out += ':';
        put(out, x, next + node_count<typename P::first_type>());
      }
      out += '}';
    } else if constexpr (is_struct<T>::value) {
      out += '{';
      [&]<size_t... I>(std::index_sequence<I...>) {
        size_t off = 0;
        (
            [&] {
              using F = std::tuple_element_t<I, decltype(v.t)>;
              if (I)
                out += ',';
              put_string(out, T::names::names[I]);
              out += ':';
              put(out, std::get<I>(v.t), next + off);
              off += node_count<F>();
            }(),
            ...);
      }(std::make_index_sequence<std::tuple_size_v<decltype(v.t)>>{});
      out += '}';
    } else if constexpr (std::is_same_v<T, std::string> || std::is_same_v<T, std::string_view>) {
      if (*nodes == 'j')
        out += minify(v);
      else if (*nodes == 'b')
        put_string(out, blob_text(v));
      else
        put_string(out, v);
    } else if constexpr (std::is_same_v<T, bool>) {
      out += v ? "true" : "false";
    } else if constexpr (std::is_same_v<T, double>) {
      out += fmt_double(v);
    } else if constexpr (is_dec_v<T>) {
      // As a double.
      out += fmt_double(std::strtod(to_text(v).c_str(), nullptr));
    } else if constexpr (is_int_v<T>) {
      out += to_text(v);
    } else {
      put_string(out, to_text(v));
    }
  }
}
// The text of a nested value (put_nested) whose JSON members
// (`nodes`, as in get()) are shown as written, unquoted.
template <class T> void put_nested_json(std::string& o, const T& x, const char* nodes) {
  if constexpr (is_opt_v<T>) {
    if (x)
      put_nested_json(o, *x, nodes);
    else
      o += "NULL";
  } else {
    const char* next = nodes[0] ? nodes + 1 : nodes;
    if constexpr (is_list<T>::value) {
      o += '[';
      bool first = true;
      for (const auto& e : x) {
        if (!first)
          o += ", ";
        first = false;
        // JSON list elements are shown as written (in structs and maps
        // they are quoted like strings).
        using E = unopt_t<std::decay_t<decltype(e)>>;
        if constexpr (std::is_convertible_v<E, std::string_view>) {
          if (*next == 'j' && !is_null(e)) {
            o += std::string_view(val(e));
            continue;
          }
        }
        put_nested_json(o, e, next);
      }
      o += ']';
    } else if constexpr (is_map<T>::value) {
      using P = typename decltype(x.v)::value_type;
      o += '{';
      bool first = true;
      for (const auto& [k, v] : x) {
        if (!first)
          o += ", ";
        first = false;
        put_nested_json(o, k, next);
        o += '=';
        put_nested_json(o, v, next + node_count<typename P::first_type>());
      }
      o += '}';
    } else if constexpr (is_struct<T>::value) {
      o += '{';
      [&]<size_t... I>(std::index_sequence<I...>) {
        size_t off = 0;
        (
            [&] {
              using F = std::tuple_element_t<I, decltype(x.t)>;
              if (I)
                o += ", ";
              nested_str(o, T::names::names[I], true);
              o += ": ";
              put_nested_json(o, std::get<I>(x.t), next + off);
              off += node_count<F>();
            }(),
            ...);
      }(std::make_index_sequence<std::tuple_size_v<decltype(x.t)>>{});
      o += '}';
    } else if constexpr (std::is_convertible_v<T, std::string_view>) {
      if (*nodes == 'b')
        put_nested(o, blob_text(x));
      else
        put_nested(o, x);
    } else {
      put_nested(o, x);
    }
  }
}
} // namespace json

// to_json(x) / CAST(x AS JSON); `nodes` flags JSON parts of x's type.
template <class R, class T> R to_json(const T& v, std::string_view nodes) {
  if constexpr (is_opt_v<T>) {
    if (!v)
      return R{};
    return to_json<R>(*v, nodes);
  } else {
    std::string out;
    json::put(out, v, nodes.data());
    return R{std::move(out)};
  }
}
// CAST(json AS T); `nodes` flags JSON parts of T.
template <class R, class T> R from_json(const T& v, std::string_view nodes) {
  if constexpr (is_opt_v<T>) {
    if (!v)
      return R{};
    return from_json<R>(*v, nodes);
  } else {
    std::string_view s = json::check(v);
    const char* p = s.data();
    const char* e = p + s.size();
    auto bad = [&](const char* what) { fail("Conversion Error: cannot cast JSON " + std::string(s) + ": " + what); };
    R out = json::get<R>(p, e, nodes.data(), bad);
    if (json::ws(p, e) != e)
      bad("unexpected text after the value");
    return out;
  }
}
// json_object(k, v, ...): the values are JSON text already (NULL: null).
template <class R, class... A> R json_object(const A&... a) {
  std::string out = "{";
  size_t i = 0;
  auto one = [&](const auto& x) {
    if (i % 2 == 0) {
      if (i)
        out += ',';
      if (is_null(x))
        fail("Invalid Input Error: json_object() keys can not be NULL");
      json::put_string(out, to_text(val(x)));
      out += ':';
    } else {
      out += is_null(x) ? std::string("null") : std::string(val(x));
    }
    ++i;
  };
  (one(a), ...);
  return R{out + "}"};
}
template <class R, class... A> R json_array(const A&... a) {
  std::string out = "[";
  bool first = true;
  auto one = [&](const auto& x) {
    if (!first)
      out += ',';
    first = false;
    out += is_null(x) ? std::string("null") : std::string(val(x));
  };
  (one(a), ...);
  return R{out + "]"};
}

using JsonList = List<std::optional<std::string>>;
struct json_extract_f {
  std::optional<std::string> operator()(std::string_view j, std::string_view path) const;
  std::optional<std::string> operator()(std::string_view j, int64_t i) const;
  JsonList operator()(std::string_view j, const JsonList& paths) const;
};
struct json_extract_string_f {
  std::optional<std::string> operator()(std::string_view j, std::string_view path) const;
  std::optional<std::string> operator()(std::string_view j, int64_t i) const;
  JsonList operator()(std::string_view j, const JsonList& paths) const;
};
// Paths with wildcards: every match.
struct json_extract_all_f {
  JsonList operator()(std::string_view j, std::string_view path) const;
};
struct json_extract_string_all_f {
  JsonList operator()(std::string_view j, std::string_view path) const;
};
struct json_exists_f {
  bool operator()(std::string_view j, std::string_view path) const;
};
struct json_type_f {
  std::optional<std::string> operator()(std::string_view j) const;
  std::optional<std::string> operator()(std::string_view j, std::string_view path) const;
};
struct json_valid_f {
  bool operator()(std::string_view j) const { return json::valid(j); }
};
struct json_structure_f {
  std::string operator()(std::string_view j) const;
};
// DuckDB's json_serialize_sql, from DuckDB's library (see duckdb_export).
struct json_serialize_sql_f {
  std::string operator()(std::string_view sql) const;
};
struct json_array_length_f {
  std::optional<uint64_t> operator()(std::string_view j) const;
  std::optional<uint64_t> operator()(std::string_view j, std::string_view path) const;
};
struct json_keys_f {
  std::optional<JsonList> operator()(std::string_view j) const;
  std::optional<JsonList> operator()(std::string_view j, std::string_view path) const;
};
struct json_contains_f {
  bool operator()(std::string_view a, std::string_view b) const;
};
// json(x): minified.
struct json_f {
  std::string operator()(std::string_view j) const { return json::minify(json::check(j)); }
};
// CAST(text AS JSON): validated, kept as written.
struct json_check_f {
  std::string operator()(std::string_view j) const {
    json::check(j);
    return std::string(j);
  }
};
struct json_pretty_f {
  std::string operator()(std::string_view j) const { return json::pretty(json::check(j)); }
};
struct json_merge_patch_f {
  std::string operator()(std::string_view a, std::string_view b) const {
    std::string_view t = json::check(a), p = json::check(b);
    // A document that is not an object is replaced by the patch as is.
    if (t.empty() || t[0] != '{')
      return json::minify(p);
    return json::merge_patch(t, p);
  }
};
// json_group_object: from the lists of keys and values (JSON text).
struct json_group_object_f {
  std::string operator()(const JsonList& k, const JsonList& v) const;
};

// JSON values (read_json): newline-delimited or any sequence of values
// (format 1), one array of them (2), or either, detected (0). With
// `records`, every value is an object whose keys are the columns;
// otherwise each whole value is the single column. Read sequentially.
class JsonReader {
public:
  JsonReader(const char* path, int format, bool records);
  JsonReader(JsonReader& base, size_t) : base_(&base) {}
  JsonReader(const JsonReader&) = delete;
  JsonReader& operator=(const JsonReader&) = delete;

  size_t split(size_t) { return 1; }
  void check_split() const {}
  size_t estimate_rows() const { return 0; }
  // Any key may appear in a later value: a missing one is NULL.
  bool has_column(std::string_view) const { return true; }
  // `json_nodes`: per node of the column's type (pre-order), 'j' if it
  // holds the JSON type (kept as JSON text).
  // `fmts`: strptime formats, joined by U+001F, that digits in json_nodes
  // name (DATE and TIMESTAMP strings read with them).
  size_t column(std::string_view name, const char* json_nodes = "", const char* fmts = "");
  size_t column_at(size_t i, const char*) { return i; }
  bool next() { return base_ ? base_->next() : step(); }

  template <class T> T get(size_t i, const char* col) const {
    if (base_)
      return base_->get<T>(i, col);
    const char* p = spans_[i].b;
    if (!p) {
      if constexpr (is_opt_v<T>)
        return T{};
      else
        bad(col, "missing value");
    }
    json::strp_fmts = &cols_[i].fmts;
    return jget<T>(p, spans_[i].e, cols_[i].nodes.c_str(), col);
  }

private:
  struct Span {
    const char* b = nullptr;
    const char* e = nullptr;
  };
  struct Col {
    std::string name, nodes;
    std::vector<std::string> fmts; // see json::strp_fmts
  };
  bool step();
  [[noreturn]] void bad(const char* col, const char* what) const;

  static const char* ws(const char* p, const char* e) { return json::ws(p, e); }
  static const char* skip(const char* p, const char* e) { return json::skip(p, e); }
  static std::string str(const char*& p, const char* e) { return json::str(p, e); }
  static std::string_view token(const char*& p, const char* e) { return json::token(p, e); }
  template <class T> T jget(const char*& p, const char* e, const char* nodes, const char* col) const {
    return json::get<T>(p, e, nodes, [&](const char* what) { bad(col, what); });
  }

  std::string path_;
  std::string data_;
  const char* p_ = nullptr;
  const char* end_ = nullptr;
  int format_ = 0;
  bool records_ = true, array_ = false, started_ = false;
  std::vector<Col> cols_;
  std::vector<Span> spans_;
  JsonReader* base_ = nullptr;
};

// A table of a SQLite database (sqlite_scan), read through libsqlite3
// (loaded when first needed). Read sequentially: split() gives one part,
// which reads through its base.
// A table or query of a PostgreSQL database, through the system's libpq
// (loaded when needed): `COPY (SELECT …) TO STDOUT` in text format. Per
// column, a name and a kind ('.' text as is, 'b' boolean, 'T' microseconds
// since the epoch, 'I' "months days micros", 'X' hex bytes, 'A' + JSON nodes
// an array as JSON).
class PgReader {
public:
  struct ColSpec {
    const char* name;
    const char* kind;
  };
  PgReader(const char* conninfo, const char* sql, std::initializer_list<ColSpec> cols);
  PgReader(PgReader& base, size_t) : base_(&base) {}
  ~PgReader();
  PgReader(const PgReader&) = delete;
  PgReader& operator=(const PgReader&) = delete;

  size_t split(size_t) { return 1; }
  void check_split() const {}
  size_t estimate_rows() const { return 0; }
  size_t column(std::string_view name);
  bool has_column(std::string_view name) const;
  size_t column_at(size_t i, const char*) { return i; }
  bool next() { return base_ ? base_->next() : step(); }

  template <class T> T get(size_t i, const char* col) const {
    if (base_)
      return base_->get<T>(i, col);
    if constexpr (is_opt<T>::value) {
      if (null_[i])
        return T{};
      return T{value<typename is_opt<T>::inner>(i, col)};
    } else {
      if (null_[i])
        fail("PostgreSQL: NULL in column \"" + std::string(col) + "\"");
      return value<T>(i, col);
    }
  }

private:
  bool step();
  [[noreturn]] void invalid(std::string_view s, const char* col) const;
  static Interval interval(std::string_view s, bool& ok);
  static std::string hex_bytes(std::string_view hex);

  template <class T> T value(size_t i, const char* col) const {
    std::string_view s = fields_[i];
    const char k = kinds_[i][0];
    T out{};
    if constexpr (std::is_same_v<T, Timestamp> || std::is_same_v<T, TimestampTz>) {
      int64_t us = 0;
      if (k == 'T' && parse_value(s, us))
        return T(us);
    } else if constexpr (std::is_same_v<T, Interval>) {
      bool ok = false;
      out = interval(s, ok);
      if (ok)
        return out;
    } else if constexpr (std::is_same_v<T, std::string>) {
      return k == 'X' ? hex_bytes(s) : std::string(s);
    } else if constexpr (is_list<T>::value) {
      const char* p = s.data();
      const char* e = p + s.size();
      auto bad = [&](const char*) { invalid(s, col); };
      out = json::get<T>(p, e, kinds_[i].c_str() + 1, bad);
      return out;
    } else {
      if (parse_value(s, out))
        return out;
    }
    invalid(s, col);
  }

  PgReader* base_ = nullptr;
  void* conn_ = nullptr;
  char* row_ = nullptr;
  std::vector<std::string> names_, kinds_;
  std::vector<std::string_view> fields_;
  std::vector<std::string> unescaped_;
  std::vector<bool> null_;
};

// A table or query of a MySQL or MariaDB database, through the system's
// client library (libmariadb or libmysqlclient, loaded when needed), in the
// text protocol. Per column, a name and a kind ('.' text as is, 'b' a
// boolean 0/1, 'z' a date or time where zero dates are NULL, 't' a TIME as
// text without trailing zero fraction digits).
class MyReader {
public:
  struct ColSpec {
    const char* name;
    const char* kind;
  };
  MyReader(const char* conninfo, const char* sql, std::initializer_list<ColSpec> cols);
  MyReader(MyReader& base, size_t) : base_(&base) {}
  ~MyReader();
  MyReader(const MyReader&) = delete;
  MyReader& operator=(const MyReader&) = delete;

  size_t split(size_t) { return 1; }
  void check_split() const {}
  size_t estimate_rows() const { return 0; }
  size_t column(std::string_view name);
  bool has_column(std::string_view name) const;
  size_t column_at(size_t i, const char*) { return i; }
  bool next() { return base_ ? base_->next() : step(); }

  template <class T> T get(size_t i, const char* col) const {
    if (base_)
      return base_->get<T>(i, col);
    if constexpr (is_opt<T>::value) {
      if (null_[i])
        return T{};
      return T{value<typename is_opt<T>::inner>(i, col)};
    } else {
      if (null_[i])
        fail("MySQL: NULL in column \"" + std::string(col) + "\"");
      return value<T>(i, col);
    }
  }

private:
  bool step();
  [[noreturn]] void invalid(std::string_view s, const char* col) const;

  template <class T> T value(size_t i, const char* col) const {
    std::string_view s = fields_[i];
    T out{};
    if constexpr (std::is_same_v<T, bool>) {
      return s != "0";
    } else if constexpr (std::is_same_v<T, std::string>) {
      return std::string(s);
    } else {
      if (parse_value(s, out))
        return out;
    }
    invalid(s, col);
  }

  MyReader* base_ = nullptr;
  void* conn_ = nullptr;
  void* res_ = nullptr;
  std::vector<std::string> names_, kinds_;
  std::vector<std::string_view> fields_;
  std::vector<std::string> times_;
  std::vector<bool> null_;
};

class SqliteReader {
public:
  SqliteReader(const char* path, const char* table);
  SqliteReader(SqliteReader& base, size_t) : base_(&base) {}
  ~SqliteReader();
  SqliteReader(const SqliteReader&) = delete;
  SqliteReader& operator=(const SqliteReader&) = delete;

  size_t split(size_t) { return 1; }
  void check_split() const {}
  size_t estimate_rows() const { return 0; }
  size_t column(std::string_view name);
  bool has_column(std::string_view name) const;
  size_t column_at(size_t i, const char*) { return i; }
  bool next() { return base_ ? base_->next() : step(); }

  template <class T> T get(size_t i, const char* col) const {
    if (base_)
      return base_->get<T>(i, col);
    const int t = type(i);
    if constexpr (is_opt<T>::value) {
      if (t == 5)
        return T{};
      return T{value<typename is_opt<T>::inner>(i, t, col)};
    } else {
      if (t == 5)
        fail(path_ + ": NULL in column \"" + col + "\"");
      return value<T>(i, t, col);
    }
  }

private:
  bool step();
  int type(size_t i) const;
  int64_t int64(size_t i) const;
  double real(size_t i) const;
  std::string_view text(size_t i) const;
  [[noreturn]] void invalid(std::string_view s, const char* col) const;

  template <class T> T value(size_t i, int t, const char* col) const {
    // SQLite's storage classes: 1 INTEGER, 2 FLOAT, 3 TEXT, 4 BLOB.
    if constexpr (std::is_integral_v<T> && !std::is_same_v<T, bool>) {
      if (t == 1)
        return T(int64(i));
    } else if constexpr (std::is_same_v<T, double>) {
      if (t == 1 || t == 2)
        return real(i);
    }
    std::string_view s = text(i);
    T out{};
    if constexpr (std::is_same_v<T, std::string>)
      out = std::string(s);
    else if (!parse_value(s, out))
      invalid(s, col);
    return out;
  }

  SqliteReader* base_ = nullptr;
  std::string path_;
  void* db_ = nullptr;
  void* stmt_ = nullptr;
  std::vector<std::string> names_;
};

class ParquetReader {
public:
  explicit ParquetReader(const char* path);
  // Part `part` of `base` (after base.split()): a contiguous range of its
  // row groups. Shares base's data.
  ParquetReader(ParquetReader& base, size_t part);
  // How many rows are left in this reader's row groups (to size buffers).
  size_t estimate_rows() const;
  ~ParquetReader();
  // Splits the row groups into at most `n` parts; returns the number.
  size_t split(size_t n);
  void check_split() const {}
  ParquetReader(const ParquetReader&) = delete;
  ParquetReader& operator=(const ParquetReader&) = delete;

  // Index of a top-level column; fails if it does not exist.
  size_t column(std::string_view name);
  bool has_column(std::string_view name) const;

  bool next() {
    if (row_ + 1 < rows_) {
      ++row_;
      return true;
    }
    return next_group();
  }

  template <class T> T get(size_t i, const char* col) const {
    const pq::Column& c = cols_[i];
    if (c.nest >= 0) {
      if constexpr (is_nested_v<unopt_t<T>>)
        return nested_get<T>(nests_[size_t(c.nest)], col);
      else
        mismatch(col);
    }
    if constexpr (is_nested_v<unopt_t<T>>) {
      mismatch(col);
    } else if constexpr (is_opt<T>::value) {
      if (c.optional && !c.valid[row_])
        return T{};
      return T{value<typename is_opt<T>::inner>(c, row_, col)};
    } else {
      if (c.optional && !c.valid[row_])
        unexpected_null(col);
      return value<T>(c, row_, col);
    }
  }

  // Checks, once when the file is opened, that column i can be read as T:
  // the file may have changed since the program was compiled.
  template <class T> void check(size_t i, const char* col) const {
    using U = unopt_t<T>;
    const pq::Column& c = cols_[i];
    if (c.nest >= 0 || is_nested_v<U>)
      return; // get() checks nested columns
    const bool bytes = c.phys == pq::BYTE_ARRAY || c.phys == pq::FIXED;
    const bool integer = c.phys == pq::INT32 || c.phys == pq::INT64;
    const bool plain_int = integer && (c.kind == pq::Kind::Plain || c.kind == pq::Kind::Unsigned);
    bool ok = true;
    if constexpr (std::is_same_v<U, std::string>)
      ok = bytes && c.kind != pq::Kind::Decimal && c.kind != pq::Kind::Interval;
    else if constexpr (std::is_same_v<U, bool>)
      ok = c.phys == pq::BOOLEAN;
    else if constexpr (std::is_same_v<U, double>)
      ok = c.phys == pq::FLOAT || c.phys == pq::DOUBLE || plain_int;
    else if constexpr (is_int_v<U>)
      ok = (plain_int && (sizeof(U) >= 8 || c.phys == pq::INT32)) || c.phys == pq::BOOLEAN ||
           (c.kind == pq::Kind::Decimal && c.scale == 0 && (integer || bytes) && sizeof(U) >= 8);
    else if constexpr (is_dec_v<U>)
      ok = (c.kind == pq::Kind::Decimal && (integer || bytes)) || plain_int;
    else if constexpr (std::is_same_v<U, Date>)
      ok = c.kind == pq::Kind::Date;
    else if constexpr (std::is_same_v<U, Timestamp> || std::is_same_v<U, TimestampTz>)
      ok = c.kind == pq::Kind::Timestamp || c.phys == pq::INT96 ||
           (std::is_same_v<U, Timestamp> && c.kind == pq::Kind::Date);
    else if constexpr (std::is_same_v<U, Time> || std::is_same_v<U, TimeTz>)
      ok = c.kind == pq::Kind::Time;
    else if constexpr (std::is_same_v<U, Interval>)
      ok = c.kind == pq::Kind::Interval || c.phys == pq::BYTE_ARRAY ||
           (c.phys == pq::FIXED && (c.type_len == 12 || c.type_len == 16));
    if (!ok)
      fail(path_ + ": column '" + col + "' is no longer " + type_name<U>() +
           " (the file changed since the program was compiled: compile it again)");
  }

private:
  // A nested column: the normalized schema (shared by the parts of a
  // split reader) and the decoded leaves of the current row group, with
  // each row's first level and value index per leaf.
  struct NestSpec {
    pq::Node root;
    std::vector<size_t> leaf_ids; // file leaf index of each leaf
  };
  struct Nest {
    std::shared_ptr<const NestSpec> spec;
    std::vector<pq::Column> leaves;
    std::vector<std::vector<uint32_t>> rl, rv;
  };
  struct NCur {
    std::vector<uint32_t> l, v;
  };
  template <class T> T nested_get(const Nest& n, const char* col) const {
    const size_t k = n.leaves.size();
    NCur c{std::vector<uint32_t>(k), std::vector<uint32_t>(k)};
    for (size_t i = 0; i < k; ++i) {
      c.l[i] = n.rl[i][row_];
      c.v[i] = n.rv[i][row_];
    }
    return nread<T>(n, n.spec->root, c, col);
  }
  static int nlevel(const Nest& n, const pq::Node& nd, const NCur& c) {
    const pq::Column& f = n.leaves[nd.leaf0];
    return f.max_def == 0 ? 0 : f.defs[c.l[nd.leaf0]];
  }
  static void nskip(const pq::Node& nd, NCur& c) {
    for (uint32_t i = nd.leaf0; i < nd.leaf0 + nd.nleaf; ++i)
      ++c.l[i];
  }
  // More elements of the list `nd` follow.
  static bool nmore(const Nest& n, const pq::Node& nd, const NCur& c) {
    const pq::Column& f = n.leaves[nd.leaf0];
    size_t li = c.l[nd.leaf0];
    return li < f.reps.size() && f.reps[li] == nd.rep;
  }
  template <class T> T nread(const Nest& n, const pq::Node& nd, NCur& c, const char* col) const {
    if constexpr (is_opt_v<T>) {
      if (nd.opt && nlevel(n, nd, c) < nd.def) {
        nskip(nd, c);
        return T{};
      }
      return T{nread<typename is_opt<T>::inner>(n, nd, c, col)};
    } else if constexpr (is_list<T>::value) {
      if (nd.kind != pq::Node::List)
        mismatch(col);
      T out;
      if (nlevel(n, nd, c) < nd.rdef) {
        nskip(nd, c);
        return out;
      }
      do
        out.v.push_back(nread<typename T::value_type>(n, nd.kids[0], c, col));
      while (nmore(n, nd, c));
      return out;
    } else if constexpr (is_map<T>::value) {
      if (nd.kind != pq::Node::Map)
        mismatch(col);
      T out;
      if (nlevel(n, nd, c) < nd.rdef) {
        nskip(nd, c);
        return out;
      }
      using P = typename decltype(out.v)::value_type;
      do {
        auto k = nread<typename P::first_type>(n, nd.kids[0], c, col);
        typename P::second_type v{};
        if (nd.kids.size() > 1)
          v = nread<typename P::second_type>(n, nd.kids[1], c, col);
        out.v.emplace_back(std::move(k), std::move(v));
      } while (nmore(n, nd, c));
      return out;
    } else if constexpr (is_struct<T>::value) {
      T out;
      constexpr size_t N = std::tuple_size_v<decltype(out.t)>;
      if (nd.kind != pq::Node::Struct || nd.kids.size() != N)
        mismatch(col);
      [&]<size_t... I>(std::index_sequence<I...>) {
        ((std::get<I>(out.t) = nread<std::tuple_element_t<I, decltype(out.t)>>(n, nd.kids[I], c, col)), ...);
      }(std::make_index_sequence<N>{});
      return out;
    } else {
      if (nd.kind != pq::Node::Leaf)
        mismatch(col);
      const pq::Column& f = n.leaves[nd.leaf0];
      uint32_t& li = c.l[nd.leaf0];
      bool present = f.max_def == 0 || f.defs[li] == f.max_def;
      ++li;
      if (!present)
        unexpected_null(col);
      return value<T>(f, c.v[nd.leaf0]++, col);
    }
  }

  template <class T> T value(const pq::Column& c, size_t r, const char* col) const {
    const bool bytes = c.phys == pq::BYTE_ARRAY || c.phys == pq::FIXED;
    if constexpr (std::is_same_v<T, std::string>) {
      if (!bytes)
        mismatch(col);
      if (c.kind == pq::Kind::Uuid)
        return pq::uuid_text(c.str[r]);
      return std::string(c.str[r]);
    } else if constexpr (std::is_same_v<T, bool>) {
      return c.n(r) != 0;
    } else if constexpr (std::is_same_v<T, double>) {
      if (c.phys == pq::FLOAT || c.phys == pq::DOUBLE)
        return std::bit_cast<double>(c.n(r));
      if (c.kind == pq::Kind::Unsigned)
        return double(uint64_t(c.n(r)));
      return double(c.n(r));
    } else if constexpr (is_int_v<T>) {
      if (bytes)
        return T(pq::be_int(c.str[r]));
      return T(c.n(r));
    } else if constexpr (std::is_same_v<T, Date>) {
      return Date{int32_t(c.n(r))};
    } else if constexpr (std::is_same_v<T, Timestamp>) {
      if (c.kind == pq::Kind::Date)
        return Timestamp(Date{int32_t(c.n(r))});
      return Timestamp(pq::unit_micros(c.n(r), c.unit));
    } else if constexpr (std::is_same_v<T, TimestampTz>) {
      return TimestampTz(pq::unit_micros(c.n(r), c.unit));
    } else if constexpr (std::is_same_v<T, Time>) {
      return Time{pq::unit_micros(c.n(r), c.unit)};
    } else if constexpr (std::is_same_v<T, TimeTz>) {
      return TimeTz(pq::unit_micros(c.n(r), c.unit), 0); // UTC
    } else if constexpr (std::is_same_v<T, Interval>) {
      std::string_view s = c.str[r];
      Interval iv;
      if (c.phys == pq::BYTE_ARRAY) {
        // As text (how DuckDB files' intervals are copied: exactly).
        if (!parse_interval(s, iv))
          fail("Conversion Error: Could not convert string '" + std::string(s) + "' to INTERVAL");
        return iv;
      }
      std::memcpy(&iv.months, s.data(), 4);
      std::memcpy(&iv.days, s.data() + 4, 4);
      if (s.size() == 16) {
        std::memcpy(&iv.micros, s.data() + 8, 8);
      } else {
        uint32_t ms;
        std::memcpy(&ms, s.data() + 8, 4);
        iv.micros = int64_t(ms) * 1000;
      }
      return iv;
    } else if constexpr (is_dec_v<T>) {
      __int128 v = bytes ? pq::be_int(c.str[r]) : __int128(c.n(r));
      if (c.kind == pq::Kind::Unsigned)
        v = __int128(uint64_t(c.n(r)));
      return T::raw(rescale(v, c.scale, T::scale));
    } else if constexpr (is_enum_v<T>) {
      // ENUMs are written as their names.
      T e;
      if (!parse_value(std::string_view(c.str[r]), e))
        fail("Conversion Error: Could not convert string '" + std::string(c.str[r]) + "' to " + type_name<T>());
      return e;
    } else {
      static_assert(sizeof(T) == 0, "unsupported Parquet column type");
    }
  }
  bool next_group();
  void decode(pq::Column& c, size_t leaf);
  // A column's settings, without its data.
  static pq::Column column_config(const pq::Column& b);
  [[noreturn]] void unexpected_null(const char* col) const;
  [[noreturn]] void mismatch(const char* col) const;

  std::string path_;
  const uint8_t* data_ = nullptr;
  size_t size_ = 0;
  bool mapped_ = false;
  std::string owned_;
  struct Meta;
  std::shared_ptr<Meta> meta_;
  std::vector<pq::Column> cols_;
  std::vector<Nest> nests_;
  std::vector<size_t> leaves_; // leaf index of each entry in cols_ (flat ones)
  std::vector<size_t> gstarts_; // first row group of each part
  size_t group_ = 0, next_g_ = 0, group_end_ = SIZE_MAX;
  size_t row_ = 0, rows_ = 0;
};

// The type of an output column, for writers that need it up front.
enum class OutKind : uint8_t {
  I8, I16, I32, I64, I128, U8, U16, U32, U64, Float, Text, Bool, Date, Timestamp, Time, Interval, Decimal,
  TimestampTz, Nested, TimeTz, Blob
};
// A node of a nested output column's type, in pre-order: LIST and MAP
// stand for their three-level Parquet groups.
struct PqNode {
  enum Kind : uint8_t { Leaf, List, Struct, Map };
  const char* name;
  Kind kind;
  OutKind leaf; // a leaf's type
  int width, scale;
  uint32_t children;
  bool opt;
};
struct OutCol {
  const char* name;
  OutKind kind;
  int width; // DECIMAL precision
  int scale;
  bool nullable;
  std::vector<PqNode> nested = {}; // OutKind::Nested: the type, root first
};

class ParquetWriter {
public:
  ParquetWriter(const char* path, std::vector<OutCol> cols);
  ~ParquetWriter() { close(); }

  template <class T> void field(const T& v) {
    if constexpr (is_nested_v<unopt_t<T>>) {
      nested_field(v);
    } else if constexpr (is_opt_v<T>) {
      if (v)
        field(*v);
      else
        null();
    } else if constexpr (std::is_same_v<std::decay_t<T>, std::nullopt_t>) {
      null();
    } else {
      put_value(next_col(), v);
    }
  }
  void end();
  void close();
  // A writer buffering rows in memory (a part of a parallel output).
  explicit ParquetWriter(std::vector<OutCol> cols);
  // Appends the rows buffered by memory writer `p`.
  void absorb(ParquetWriter& p);

private:
  struct ChunkInfo {
    size_t off, bytes, nulls, values;
  };
  struct GroupInfo {
    size_t rows = 0, bytes = 0;
    std::vector<ChunkInfo> cols;
  };
  void init(const std::vector<OutCol>& cols);
  struct Buf {
    OutCol spec;
    pq::Phys phys;
    std::string data;
    std::vector<uint8_t> defs;
    size_t nulls = 0;
    size_t bits = 0; // BOOLEAN values so far
    // A leaf of a nested column: its levels, maximum levels, path in the
    // schema, and the first level of each row.
    bool nested = false;
    int16_t max_def = 0, max_rep = 0;
    std::vector<uint8_t> reps;
    std::vector<uint32_t> row_starts;
    std::vector<std::string> path;
    template <class V> void put(V v) { data.append(reinterpret_cast<const char*>(&v), sizeof v); }
    void put_bool(bool v) {
      if (bits % 8 == 0)
        data.push_back(0);
      data.back() |= char(v << (bits % 8));
      ++bits;
    }
    void put_be16(__int128 v) {
      char b[16];
      for (int i = 15; i >= 0; --i, v >>= 8)
        b[i] = char(v & 0xff);
      data.append(b, 16);
    }
  };
  template <class T> static void put_value(Buf& b, const T& v) {
    if constexpr (std::is_same_v<T, bool>) {
      b.put_bool(v);
    } else if constexpr (is_int_v<T>) {
      if constexpr (sizeof(T) > 8)
        b.put_be16(__int128(v));
      else if constexpr (sizeof(T) == 8)
        b.put(int64_t(v));
      else
        b.put(int32_t(v));
    } else if constexpr (std::is_same_v<T, double>) {
      b.put(v);
    } else if constexpr (std::is_same_v<T, Date>) {
      b.put(v.days);
    } else if constexpr (std::is_same_v<T, Timestamp> ||
                         std::is_same_v<T, TimestampTz> ||
                         std::is_same_v<T, Time>) {
      b.put(v.micros);
    } else if constexpr (std::is_same_v<T, TimeTz>) {
      // The UTC time of day (the offset is lost).
      b.put((v.utc() % MICROS_PER_DAY + MICROS_PER_DAY) % MICROS_PER_DAY);
    } else if constexpr (std::is_same_v<T, Interval>) {
      b.put(v.months);
      b.put(v.days);
      b.put(v.micros);
    } else if constexpr (is_dec_v<T>) {
      if (b.phys == pq::INT32)
        b.put(int32_t(v.v));
      else if (b.phys == pq::INT64)
        b.put(int64_t(v.v));
      else
        b.put_be16(v.v);
    } else {
      std::string_view s(v);
      b.put(uint32_t(s.size()));
      b.data.append(s);
    }
  }
  // The number of leaves of a nested type.
  template <class T> static constexpr size_t leaf_count() {
    using U = unopt_t<T>;
    if constexpr (is_list<U>::value) {
      return leaf_count<typename U::value_type>();
    } else if constexpr (is_map<U>::value) {
      using P = typename decltype(U::v)::value_type;
      return leaf_count<typename P::first_type>() +
             leaf_count<typename P::second_type>();
    } else if constexpr (is_struct<U>::value) {
      return []<class... F>(std::tuple<F...>*) {
        return (size_t(0) + ... + leaf_count<F>());
      }(static_cast<decltype(U::t)*>(nullptr));
    } else {
      return 1;
    }
  }
  void level(size_t leaf, int r, int d) {
    Buf& b = cols_[leaf];
    b.reps.push_back(uint8_t(r));
    b.defs.push_back(uint8_t(d));
    if (d < b.max_def)
      ++b.nulls;
  }
  // An absent value: one entry, at levels (r, d), in each of its leaves.
  template <class T> void absent(size_t leaf, int r, int d) {
    for (size_t k = 0; k < leaf_count<T>(); ++k)
      level(leaf + k, r, d);
  }
  // Dremel striping: value `v` of a node at repetition level r (of its
  // first entry), definition level d (its parent present), inside `depth`
  // repeated nodes.
  template <class T> void put_nested(size_t leaf, int r, int d, int depth, const T& v) {
    if constexpr (is_opt_v<T>) {
      if (!v)
        absent<T>(leaf, r, d);
      else
        put_nested(leaf, r, d + 1, depth, *v);
    } else if constexpr (is_list<T>::value || is_map<T>::value) {
      using E = typename decltype(v.v)::value_type;
      if (v.v.empty()) {
        absent<T>(leaf, r, d);
        return;
      }
      bool first = true;
      for (const auto& e : v.v) {
        const int er = first ? r : depth + 1;
        first = false;
        if constexpr (is_map<T>::value) {
          put_nested(leaf, er, d + 1, depth + 1, e.first);
          put_nested(leaf + leaf_count<typename E::first_type>(), er, d + 1, depth + 1, e.second);
        } else {
          put_nested(leaf, er, d + 1, depth + 1, e);
        }
      }
    } else if constexpr (is_struct<T>::value) {
      size_t at = leaf;
      std::apply(
          [&](const auto&... f) {
            ((put_nested(at, r, d, depth, f), at += leaf_count<std::decay_t<decltype(f)>>()), ...);
          },
          v.t);
    } else {
      level(leaf, r, d);
      Buf& b = cols_[leaf];
      if (d < b.max_def)
        fail(path_ + ": internal error: Parquet levels of column \"" + b.spec.name + "\"");
      put_value(b, v);
    }
  }
  template <class T> void nested_field(const T& v) {
    const size_t c = ci_++;
    const size_t leaf = first_[c];
    const size_t n = first_[c + 1] - leaf;
    if constexpr (leaf_count<T>() != 0)
      if (n != leaf_count<T>())
        fail(path_ + ": internal error: leaves of column \"" + outs_[c].name + "\"");
    for (size_t k = 0; k < n; ++k)
      cols_[leaf + k].row_starts.push_back(uint32_t(cols_[leaf + k].defs.size()));
    if constexpr (is_opt_v<T>) {
      if (!v) {
        if (!outs_[c].nullable)
          fail(path_ + ": NULL in NOT NULL column \"" + outs_[c].name + "\"");
        absent<T>(leaf, 0, 0);
        return;
      }
      put_nested(leaf, 0, outs_[c].nullable ? 1 : 0, 0, *v);
    } else {
      put_nested(leaf, 0, outs_[c].nullable ? 1 : 0, 0, v);
    }
  }
  Buf& next_col() {
    Buf& b = cols_[first_[ci_++]];
    if (b.spec.nullable)
      b.defs.push_back(1);
    return b;
  }
  void null();
  void check_group();
  void flush_group();
  void write(std::string_view s);

  std::string path_;
  FILE* f_ = nullptr;
  bool memory_ = false;
  std::vector<Buf> cols_; // one per leaf
  std::vector<OutCol> outs_;
  std::vector<size_t> first_; // each output column's first leaf, then the end
  size_t ci_ = 0;
  size_t rows_ = 0, total_rows_ = 0;
  size_t offset_ = 0;
  std::vector<GroupInfo> groups_;
};

// The output of a query: CSV, or Parquet when the path ends in `.parquet`.
class Writer {
public:
  Writer(const char* path, std::vector<OutCol> cols);
  // The output of thread t of a parallel pipeline: 0 writes directly, the
  // others buffer until close(), which appends them in order.
  Writer& part(size_t t);
  template <class T> void field(const T& v) {
    if (pq_)
      pq_->field(v);
    else
      csv_->field(v);
  }
  // A nested value with JSON members (`nodes`, as in json::get).
  // A BLOB: bytes in Parquet, escaped text in CSV.
  template <class T> void field_blob(const T& v) {
    if (pq_) {
      pq_->field(v);
    } else if constexpr (is_opt_v<T>) {
      if (v)
        csv_->field(std::string_view(blob_text(*v)));
      else
        csv_->field(v);
    } else {
      csv_->field(std::string_view(blob_text(v)));
    }
  }
  template <class T> void field_json(const T& v, std::string_view nodes) {
    if (pq_) {
      pq_->field(v);
    } else if constexpr (is_opt_v<T>) {
      if (v)
        field_json(*v, nodes);
      else
        csv_->field(v);
    } else {
      std::string o;
      json::put_nested_json(o, v, nodes.data());
      csv_->field(std::string_view(o));
    }
  }
  void end() {
    if (pq_)
      pq_->end();
    else
      csv_->end();
  }
  void close();

private:
  Writer(std::vector<OutCol> cols, bool parquet);
  std::vector<OutCol> cols_;
  // Writing to a file (not stdout): thread 0 writes directly. (Output to
  // stdout is buffered, as a retry_sequential could not take it back.)
  bool direct_ = false;
  std::vector<std::unique_ptr<Writer>> parts_;
  std::unique_ptr<CsvWriter> csv_;
  std::unique_ptr<ParquetWriter> pq_;
};

// ------------------------------------------------------- nested functions
//
// Constructors take the result type R; the `_f` functors run on non-NULL
// arguments (castql::call makes them NULL-propagating).

template <class R, class... A> R list_value(const A&... a) {
  R r;
  r.v.reserve(sizeof...(A));
  (r.v.push_back(member_cast<typename R::value_type>(a)), ...);
  return r;
}
template <class R, class... A> R struct_pack(const A&... a) {
  R r;
  [&]<size_t... I>(std::index_sequence<I...>) {
    ((std::get<I>(r.t) = member_cast<std::tuple_element_t<I, decltype(r.t)>>(a)), ...);
  }(std::index_sequence_for<A...>{});
  return r;
}
template <class R> void map_put(R& m, const auto& k, const auto& v) {
  using P = typename decltype(m.v)::value_type;
  if (is_null(k))
    fail("Invalid Input Error: Map keys can not be NULL.");
  auto key = member_cast<typename P::first_type>(val(k));
  for (const auto& e : m.v)
    if (e.first == key)
      fail("Invalid Input Error: Map keys must be unique.");
  m.v.emplace_back(std::move(key), member_cast<typename P::second_type>(v));
}
template <class R> void map_fill(R&) {}
template <class R, class K, class V, class... Rest> void map_fill(R& m, const K& k, const V& v, const Rest&... rest) {
  map_put(m, k, v);
  map_fill(m, rest...);
}
template <class R, class... A> R map_value(const A&... a) {
  R m;
  map_fill(m, a...);
  return m;
}
// map(keys, values)
struct map_lists_f {
  template <class K, class V> auto operator()(const List<K>& k, const List<V>& v) const {
    if (k.size() != v.size())
      fail("Invalid Input Error: Key list has a different size from Value list (" + std::to_string(k.size()) +
           " keys, " + std::to_string(v.size()) + " values)");
    Map<typename is_opt<K>::inner, V> m;
    for (size_t i = 0; i < k.size(); ++i)
      map_put(m, k[i], v[i]);
    return m;
  }
};
template <size_t I> struct field_f {
  template <class S> auto operator()(const S& s) const { return std::get<I>(s.t); }
};
struct list_len_f {
  template <class L> int64_t operator()(const L& l) const { return int64_t(l.size()); }
};
// l[i]: 1-based, negative from the end, NULL outside.
struct list_extract_f {
  template <class E> E operator()(const List<E>& l, int64_t i) const {
    int64_t n = int64_t(l.size());
    if (i < 0)
      i += n + 1;
    if (i < 1 || i > n)
      return E{};
    return l[size_t(i - 1)];
  }
  std::optional<std::string> operator()(std::string_view s, int64_t i) const;
};
// m[k]: the value, NULL if absent.
struct map_get_f {
  template <class K, class V, class X> V operator()(const Map<K, V>& m, const X& k) const {
    for (const auto& [mk, mv] : m)
      if (mk == k)
        return mv;
    return V{};
  }
};
// map_extract(m, k): [value] or [].
struct map_extract_f {
  template <class K, class V, class X> List<V> operator()(const Map<K, V>& m, const X& k) const {
    List<V> r;
    for (const auto& [mk, mv] : m)
      if (mk == k)
        r.v.push_back(mv);
    return r;
  }
};
struct map_keys_f {
  template <class K, class V> List<std::optional<K>> operator()(const Map<K, V>& m) const {
    List<std::optional<K>> r;
    for (const auto& e : m)
      r.v.emplace_back(e.first);
    return r;
  }
};
struct map_values_f {
  template <class K, class V> List<V> operator()(const Map<K, V>& m) const {
    List<V> r;
    for (const auto& e : m)
      r.v.push_back(e.second);
    return r;
  }
};
// l[b:e], both 1-based and inclusive (0 is 1, negative from the end).
struct list_slice_f {
  template <class L> L operator()(const L& l, int64_t b, int64_t e) const {
    int64_t n = int64_t(l.size());
    if (b < 0)
      b += n + 1;
    if (e < 0)
      e += n + 1;
    b = std::max<int64_t>(b, 1);
    e = std::min(e, n);
    L r;
    for (int64_t i = b; i <= e; ++i)
      r.v.push_back(l[size_t(i - 1)]);
    return r;
  }
  std::string operator()(std::string_view s, int64_t b, int64_t e) const;
};
struct list_contains_f {
  template <class E, class X> bool operator()(const List<E>& l, const X& x) const {
    for (const auto& e : l)
      if (!is_null(e) && val(e) == x)
        return true;
    return false;
  }
};
// list_position(l, x): first 1-based index of x (NULL finds NULL).
template <class R, class L, class X> R list_position(const L& l, const X& x) {
  if (is_null(l))
    return R{};
  int32_t i = 1;
  for (const auto& e : val(l)) {
    if (is_null(x) ? is_null(e) : (!is_null(e) && val(e) == val(x)))
      return R{i};
    ++i;
  }
  return R{};
}
// list_concat: a NULL list counts as empty, unless both are NULL.
template <class R, class A, class B> R list_concat(const A& a, const B& b) {
  if (is_null(a) && is_null(b))
    return R{};
  res_t<R> r;
  if (!is_null(a))
    r.v = val(a).v;
  if (!is_null(b))
    r.v.insert(r.v.end(), val(b).v.begin(), val(b).v.end());
  return R{std::move(r)};
}
template <class R, class L, class X> R list_append(const L& l, const X& x) {
  res_t<R> r;
  if (!is_null(l))
    r.v = val(l).v;
  r.v.push_back(member_cast<typename res_t<R>::value_type>(x));
  return R{std::move(r)};
}
template <class R, class X, class L> R list_prepend(const X& x, const L& l) {
  res_t<R> r;
  r.v.push_back(member_cast<typename res_t<R>::value_type>(x));
  if (!is_null(l))
    r.v.insert(r.v.end(), val(l).v.begin(), val(l).v.end());
  return R{std::move(r)};
}
struct list_reverse_f {
  template <class L> L operator()(const L& l) const {
    L r = l;
    std::reverse(r.v.begin(), r.v.end());
    return r;
  }
};
template <bool desc, bool nulls_first> struct list_sort_t {
  template <class L> L operator()(const L& l) const {
    L r = l;
    std::stable_sort(r.v.begin(), r.v.end(), [&](const auto& a, const auto& b) {
      if (is_null(a) || is_null(b))
        return is_null(a) != is_null(b) && is_null(a) == nulls_first;
      int c = member_cmp(val(a), val(b));
      return desc ? c > 0 : c < 0;
    });
    return r;
  }
};
using list_sort_f = list_sort_t<false, false>;
using list_sort_desc_f = list_sort_t<true, false>;
using list_sort_nf_f = list_sort_t<false, true>;
using list_sort_desc_nf_f = list_sort_t<true, true>;
// list_distinct: the distinct non-NULL elements (sorted).
struct list_distinct_f {
  template <class L> L operator()(const L& l) const {
    L r;
    for (const auto& e : l)
      if (!is_null(e))
        r.v.push_back(e);
    std::sort(r.v.begin(), r.v.end(), [](const auto& a, const auto& b) { return member_cmp(a, b) < 0; });
    r.v.erase(std::unique(r.v.begin(), r.v.end(), [](const auto& a, const auto& b) { return member_cmp(a, b) == 0; }),
              r.v.end());
    return r;
  }
};
struct list_unique_f {
  template <class L> uint64_t operator()(const L& l) const { return list_distinct_f{}(l).size(); }
};
struct list_count_f {
  template <class L> int64_t operator()(const L& l) const {
    int64_t n = 0;
    for (const auto& e : l)
      n += !is_null(e);
    return n;
  }
};
struct flatten_f {
  template <class E> E operator()(const List<std::optional<E>>& l) const {
    E r;
    for (const auto& e : l)
      if (e)
        r.v.insert(r.v.end(), e->v.begin(), e->v.end());
    return r;
  }
};
struct list_has_any_f {
  template <class A, class B> bool operator()(const A& a, const B& b) const {
    for (const auto& x : a)
      if (!is_null(x) && list_contains_f{}(b, val(x)))
        return true;
    return false;
  }
};
struct list_has_all_f {
  template <class A, class B> bool operator()(const A& a, const B& b) const {
    for (const auto& x : b)
      if (!is_null(x) && !list_contains_f{}(a, val(x)))
        return false;
    return true;
  }
};
// list_sum / list_min / ... (kind 0 sum, 1 min, 2 max, 3 avg, 4 first, 5 last).
template <class R, int Kind, class L> R list_fold(const L& l) {
  using T = res_t<R>;
  if (is_null(l))
    return R{};
  const auto& v = val(l);
  if constexpr (Kind == 4 || Kind == 5) {
    if (v.empty())
      return R{};
    return conv<R>(Kind == 4 ? v.v.front() : v.v.back());
  } else {
    bool any = false;
    T acc{};
    double sum = 0;
    size_t n = 0;
    for (const auto& e : v) {
      if (is_null(e))
        continue;
      if constexpr (Kind == 0) {
        if constexpr (is_dec_v<T>)
          acc = any ? add(acc, member_cast<T>(val(e))) : member_cast<T>(val(e));
        else
          acc = any ? add(acc, conv<T>(val(e))) : conv<T>(val(e));
      } else if constexpr (Kind == 1 || Kind == 2) {
        auto x = conv<T>(val(e));
        if (!any || (Kind == 1 ? member_cmp(x, acc) < 0 : member_cmp(x, acc) > 0))
          acc = x;
      } else {
        sum += cast_f<double>{}(val(e));
        ++n;
      }
      any = true;
    }
    if (!any)
      return R{};
    if constexpr (Kind == 3)
      return R{sum / double(n)};
    else
      return R{acc};
  }
}
// array_to_string(l, sep): the non-NULL elements as text.
struct list_join_f {
  template <class L> std::string operator()(const L& l, std::string_view sep) const {
    std::string r;
    bool first = true;
    for (const auto& e : l) {
      if (is_null(e))
        continue;
      if (!first)
        r += sep;
      first = false;
      r += cast_f<std::string>{}(val(e));
    }
    return r;
  }
};
// range(a, b, step) (exclusive) and generate_series (inclusive) as lists.
template <bool Inclusive> struct range_list_t {
  List<std::optional<int64_t>> operator()(int64_t a, int64_t b, int64_t step) const {
    if (step == 0)
      fail("Binder Error: interval cannot be 0!");
    List<std::optional<int64_t>> r;
    for (int64_t x = a; step > 0 ? (Inclusive ? x <= b : x < b) : (Inclusive ? x >= b : x > b); x += step)
      r.v.emplace_back(x);
    return r;
  }
};
using range_list_f = range_list_t<false>;
using series_list_f = range_list_t<true>;
template <class R, class L> R list_sum(const L& l) { return list_fold<R, 0>(l); }
template <class R, class L> R list_min(const L& l) { return list_fold<R, 1>(l); }
template <class R, class L> R list_max(const L& l) { return list_fold<R, 2>(l); }
template <class R, class L> R list_avg(const L& l) { return list_fold<R, 3>(l); }
template <class R, class L> R list_first(const L& l) { return list_fold<R, 4>(l); }
template <class R, class L> R list_last(const L& l) { return list_fold<R, 5>(l); }
struct string_split_f {
  List<std::optional<std::string>> operator()(std::string_view s, std::string_view sep) const;
};
List<std::optional<std::string>> regex_split(const void* re, std::string_view s);
struct regexp_split_f {
  RegexCache* c;
  List<std::optional<std::string>> operator()(std::string_view s, std::string_view p,
                                              std::string_view o = "") const {
    return regex_split(c->get(p, o), s);
  }
};

// ------------------------------------------------------- aggregate states
//
// `{name}_agg<R, A...>`: the state of aggregate `name` producing an R (an
// optional when the result can be NULL) from per-row values of the base
// types A. add() takes the row's values as they are (optionals included) and
// decides about NULLs itself; result() may be called repeatedly (window
// frames grow) and does not change the state's meaning.


template <class R, class A> struct count_if_agg {
  __int128 n = 0;
  bool any = false;
  template <class X> void add(const X& x) {
    if (is_null(x))
      return;
    any = true;
    n += val(x) ? 1 : 0;
  }
  void merge(const count_if_agg& o) {
    n += o.n;
    any = any || o.any;
  }
  R result() const { return any ? conv<R>(n) : R{}; }
};

template <class R, class A> struct bool_and_agg {
  bool acc = true, any = false;
  template <class X> void add(const X& x) {
    if (!is_null(x)) {
      acc = acc && val(x);
      any = true;
    }
  }
  void merge(const bool_and_agg& o) {
    acc = acc && o.acc;
    any = any || o.any;
  }
  R result() const { return any ? conv<R>(acc) : R{}; }
};
template <class R, class A> struct bool_or_agg {
  bool acc = false, any = false;
  template <class X> void add(const X& x) {
    if (!is_null(x)) {
      acc = acc || val(x);
      any = true;
    }
  }
  void merge(const bool_or_agg& o) {
    acc = acc || o.acc;
    any = any || o.any;
  }
  R result() const { return any ? conv<R>(acc) : R{}; }
};

// arg_max(arg, val) / arg_min: rows where either is NULL are skipped; the
// first row wins ties.
template <class R, class A, class B, bool Max> struct arg_ext_agg {
  std::optional<A> arg;
  std::optional<B> best;
  template <class X, class Y> void add(const X& a, const Y& b) {
    if (is_null(a) || is_null(b))
      return;
    const auto& v = val(b);
    if (!best || (Max ? *best < v : v < *best)) {
      best = conv<B>(v);
      arg = conv<A>(val(a));
    }
  }
  // `o` saw later rows: it wins only if strictly better.
  void merge(const arg_ext_agg& o) {
    if (o.best && (!best || (Max ? *best < *o.best : *o.best < *best))) {
      best = o.best;
      arg = o.arg;
    }
  }
  R result() const { return conv<R>(arg); }
};
template <class R, class A, class B> using arg_max_agg = arg_ext_agg<R, A, B, true>;
template <class R, class A, class B> using arg_min_agg = arg_ext_agg<R, A, B, false>;

// Linear interpolation for quantile_cont (and median) between two values.
template <class R, class A> inline R lerp(const A& lo, const A& hi, double d) {
  if (d == 0 || !(lo < hi || hi < lo))
    return conv<R>(lo);
  if constexpr (is_dec_v<A>) {
    double raw = double(lo.v) + double(hi.v - lo.v) * d;
    return conv<R>(A::raw(__int128(std::llround(raw))));
  } else if constexpr (std::is_floating_point_v<A> || is_int_v<A>) {
    return conv<R>(double(lo) + (double(hi) - double(lo)) * d);
  } else {
    return conv<R>(lo); // not interpolated (the binder only uses numbers)
  }
}

// quantile_disc / quantile_cont / median. `q` in [0, 1]; `desc` counts
// from the top (negative quantiles, percentile ... ORDER BY x DESC).
template <class R, class A> struct quantile_agg {
  double q = 0.5;
  bool cont = false, desc = false;
  mutable std::vector<A> v;
  quantile_agg() = default;
  quantile_agg(double q_, bool cont_, bool desc_) : q(q_), cont(cont_), desc(desc_) {}
  template <class X> void add(const X& x) {
    if (!is_null(x))
      v.push_back(conv<A>(val(x)));
  }
  void merge(const quantile_agg& o) { v.insert(v.end(), o.v.begin(), o.v.end()); }
  R result() const {
    if (v.empty())
      return R{};
    size_t n = v.size();
    if (!cont) {
      // The ceil(n * q)-th smallest value.
      double k = std::ceil(double(n) * q) - 1;
      size_t idx = k < 0 ? 0 : std::min(n - 1, size_t(k));
      if (desc)
        idx = n - 1 - idx;
      std::nth_element(v.begin(), v.begin() + ptrdiff_t(idx), v.end());
      return conv<R>(v[idx]);
    }
    double pos = double(n - 1) * (desc ? 1 - q : q);
    size_t lo = size_t(std::floor(pos)), hi = size_t(std::ceil(pos));
    std::nth_element(v.begin(), v.begin() + ptrdiff_t(lo), v.end());
    A a = v[lo];
    A b = hi == lo ? a : *std::min_element(v.begin() + ptrdiff_t(lo) + 1, v.end());
    return lerp<R>(a, b, pos - double(lo));
  }
};

inline double to_double(double x) { return x; }
template <class T> inline double to_double(const T& x) { return double(x); }

// var_samp, var_pop, stddev_samp, stddev_pop (Welford's algorithm).
template <class R, class A> struct var_agg {
  int mode = 0; // 0 var_samp, 1 var_pop, 2 stddev_samp, 3 stddev_pop
  int64_t n = 0;
  double mean = 0, m2 = 0;
  var_agg() = default;
  explicit var_agg(int m) : mode(m) {}
  template <class X> void add(const X& x) {
    if (is_null(x))
      return;
    double d = to_double(val(x));
    ++n;
    double delta = d - mean;
    mean += delta / double(n);
    m2 += delta * (d - mean);
  }
  // Chan et al.'s pairwise combination.
  void merge(const var_agg& o) {
    if (o.n == 0)
      return;
    if (n == 0) {
      n = o.n;
      mean = o.mean;
      m2 = o.m2;
      return;
    }
    double nn = double(n + o.n), delta = o.mean - mean;
    m2 += o.m2 + delta * delta * double(n) * double(o.n) / nn;
    mean += delta * double(o.n) / nn;
    n += o.n;
  }
  R result() const {
    bool samp = mode == 0 || mode == 2;
    if (n == 0 || (samp && n < 2))
      return R{};
    double v = m2 / double(samp ? n - 1 : n);
    return conv<R>(mode >= 2 ? std::sqrt(v) : v);
  }
};

// mode(): the most frequent value; ties go to the value seen first.
template <class R, class A> struct mode_agg {
  FlatMap<A, std::pair<int64_t, int64_t>> counts;
  int64_t seen = 0;
  template <class X> void add(const X& x) {
    if (is_null(x))
      return;
    auto [it, fresh] = counts.try_emplace(conv<A>(val(x)), 0, seen);
    ++it->second.first;
    ++seen;
  }
  // `o`'s first sightings come after all of this state's rows.
  void merge(const mode_agg& o) {
    for (const auto& [k, c] : o.counts) {
      auto [it, fresh] = counts.try_emplace(k, 0, seen + c.second);
      it->second.first += c.first;
    }
    seen += o.seen;
  }
  R result() const {
    const A* best = nullptr;
    std::pair<int64_t, int64_t> bc{0, 0};
    for (const auto& [k, c] : counts)
      if (!best || c.first > bc.first || (c.first == bc.first && c.second < bc.second)) {
        best = &k;
        bc = c;
      }
    return best ? conv<R>(*best) : R{};
  }
};

// list() / array_agg(): the values in input order (NULLs included); NULL
// for no rows.
template <class R, class A> struct list_agg {
  res_t<R> l;
  bool any = false;
  template <class X> void add(const X& x) {
    l.v.push_back(member_cast<typename res_t<R>::value_type>(x));
    any = true;
  }
  void merge(const list_agg& o) {
    l.v.insert(l.v.end(), o.l.v.begin(), o.l.v.end());
    any = any || o.any;
  }
  R result() const { return any ? R{l} : R{}; }
};

template <class R, class A> struct first_agg {
  bool seen = false;
  R v{};
  template <class X> void add(const X& x) {
    if (!seen) {
      v = conv<R>(x);
      seen = true;
    }
  }
  void merge(const first_agg& o) {
    if (!seen && o.seen) {
      v = o.v;
      seen = true;
    }
  }
  R result() const { return v; }
};
template <class R, class A> struct last_agg {
  R v{};
  bool seen = false;
  template <class X> void add(const X& x) {
    v = conv<R>(x);
    seen = true;
  }
  void merge(const last_agg& o) {
    if (o.seen) {
      v = o.v;
      seen = true;
    }
  }
  R result() const { return v; }
};
template <class R, class A> struct any_value_agg {
  R v{};
  bool seen = false;
  template <class X> void add(const X& x) {
    if (!seen && !is_null(x)) {
      v = conv<R>(val(x));
      seen = true;
    }
  }
  void merge(const any_value_agg& o) {
    if (!seen && o.seen) {
      v = o.v;
      seen = true;
    }
  }
  R result() const { return v; }
};

template <class R, class A> struct product_agg {
  double p = 1;
  bool any = false;
  template <class X> void add(const X& x) {
    if (!is_null(x)) {
      p *= to_double(val(x));
      any = true;
    }
  }
  void merge(const product_agg& o) {
    p *= o.p;
    any = any || o.any;
  }
  R result() const { return any ? conv<R>(p) : R{}; }
};

template <class R, class A> struct geomean_agg {
  double s = 0;
  int64_t n = 0;
  template <class X> void add(const X& x) {
    if (!is_null(x)) {
      s += std::log(to_double(val(x)));
      ++n;
    }
  }
  void merge(const geomean_agg& o) {
    s += o.s;
    n += o.n;
  }
  R result() const { return n ? conv<R>(std::exp(s / double(n))) : R{}; }
};

// Kahan-Babuska summation (fsum / sumkahan / kahan_sum).
template <class R, class A> struct fsum_agg {
  double sum = 0, err = 0;
  bool any = false;
  template <class X> void add(const X& x) {
    if (is_null(x))
      return;
    double v = to_double(val(x)), t = sum + v;
    err += std::fabs(sum) >= std::fabs(v) ? (sum - t) + v : (v - t) + sum;
    sum = t;
    any = true;
  }
  void merge(const fsum_agg& o) {
    if (!o.any)
      return;
    double v = o.sum, t = sum + v;
    err += (std::fabs(sum) >= std::fabs(v) ? (sum - t) + v : (v - t) + sum) + o.err;
    sum = t;
    any = true;
  }
  R result() const { return any ? conv<R>(sum + err) : R{}; }
};

// Two-variable statistics over rows where both values are non-NULL: the
// first argument is y, the second x (as in regr_slope(y, x)).
template <class R, class A, class B> struct cov_agg {
  enum Mode {
    COVAR_POP, COVAR_SAMP, CORR, SLOPE, INTERCEPT, R2, AVGX, AVGY, SXX, SYY, SXY, COUNT
  };
  int mode = 0;
  int64_t n = 0;
  double mx = 0, my = 0, c = 0, m2x = 0, m2y = 0;
  cov_agg() = default;
  explicit cov_agg(int m) : mode(m) {}
  template <class Y, class X> void add(const Y& yv, const X& xv) {
    if (is_null(yv) || is_null(xv))
      return;
    double y = to_double(val(yv)), x = to_double(val(xv));
    ++n;
    double dx = x - mx, dy = y - my;
    mx += dx / double(n);
    my += dy / double(n);
    c += dx * (y - my);
    m2x += dx * (x - mx);
    m2y += dy * (y - my);
  }
  void merge(const cov_agg& o) {
    if (o.n == 0)
      return;
    if (n == 0) {
      int m = mode;
      *this = o;
      mode = m;
      return;
    }
    double na = double(n), nb = double(o.n), nn = na + nb;
    double dx = o.mx - mx, dy = o.my - my, f = na * nb / nn;
    c += o.c + dx * dy * f;
    m2x += o.m2x + dx * dx * f;
    m2y += o.m2y + dy * dy * f;
    mx += dx * nb / nn;
    my += dy * nb / nn;
    n += o.n;
  }
  R result() const {
    if (mode == COUNT)
      return conv<R>(n);
    if (n == 0 || (mode == COVAR_SAMP && n < 2))
      return R{};
    double nn = double(n);
    double vx = m2x / nn, vy = m2y / nn, cov = c / nn;
    switch (mode) {
    case COVAR_POP: return conv<R>(cov);
    case COVAR_SAMP: return conv<R>(c / (nn - 1));
    case CORR: return conv<R>(cov / (std::sqrt(vx) * std::sqrt(vy)));
    case SLOPE: return conv<R>(cov / vx);
    case INTERCEPT: return conv<R>(my - (cov / vx) * mx);
    case R2: {
      if (vx == 0)
        return R{};
      if (vy == 0)
        return conv<R>(1.0);
      double r = cov / (std::sqrt(vx) * std::sqrt(vy));
      return conv<R>(r * r);
    }
    case AVGX: return conv<R>(mx);
    case AVGY: return conv<R>(my);
    case SXX: return conv<R>(m2x);
    case SYY: return conv<R>(m2y);
    default: return conv<R>(c);
    }
  }
};

// skewness / kurtosis (sample) and kurtosis_pop, from power sums.
template <class R, class A> struct moment_agg {
  int mode = 0; // 0 skewness, 1 kurtosis, 2 kurtosis_pop
  int64_t n = 0;
  double s1 = 0, s2 = 0, s3 = 0, s4 = 0;
  moment_agg() = default;
  explicit moment_agg(int m) : mode(m) {}
  template <class X> void add(const X& x) {
    if (is_null(x))
      return;
    double v = to_double(val(x));
    ++n;
    s1 += v;
    s2 += v * v;
    s3 += v * v * v;
    s4 += v * v * v * v;
  }
  void merge(const moment_agg& o) {
    n += o.n;
    s1 += o.s1;
    s2 += o.s2;
    s3 += o.s3;
    s4 += o.s4;
  }
  R result() const {
    double nn = double(n), t = 1 / nn;
    if (mode == 0) {
      if (n <= 2)
        return R{};
      double p = std::pow(t * (s2 - s1 * s1 * t), 3);
      if (p < 0)
        p = 0;
      double div = std::sqrt(p);
      if (div == 0)
        return R{};
      double t1 = std::sqrt(nn * (nn - 1)) / (nn - 2);
      return conv<R>(t1 * t * (s3 - 3 * s2 * s1 * t + 2 * std::pow(s1, 3) * t * t) / div);
    }
    if (n <= (mode == 1 ? 3 : 0))
      return R{};
    if (s2 - s1 * s1 * t == 0)
      return R{};
    double m4 = t * (s4 - 4 * s3 * s1 * t + 6 * s2 * s1 * s1 * t * t - 3 * std::pow(s1, 4) * std::pow(t, 3));
    double m2 = t * (s2 - s1 * s1 * t);
    if (m2 <= 0)
      return R{};
    if (mode == 2)
      return conv<R>(m4 / (m2 * m2) - 3);
    return conv<R>((nn - 1) * ((nn + 1) * m4 / (m2 * m2) - 3 * (nn - 1)) / ((nn - 2) * (nn - 3)));
  }
};

template <class R, class A> struct entropy_agg {
  FlatMap<A, int64_t> counts;
  int64_t n = 0;
  template <class X> void add(const X& x) {
    if (is_null(x))
      return;
    ++counts[conv<A>(val(x))];
    ++n;
  }
  void merge(const entropy_agg& o) {
    for (const auto& kv : o.counts)
      counts[kv.first] += kv.second;
    n += o.n;
  }
  R result() const {
    double e = 0;
    for (const auto& kv : counts) {
      double p = double(kv.second) / double(n);
      e -= p * std::log2(p);
    }
    return conv<R>(e);
  }
};

template <class R, class A> struct approx_count_distinct_agg {
  FlatSet<A> seen;
  template <class X> void add(const X& x) {
    if (!is_null(x))
      seen.insert(conv<A>(val(x)));
  }
  void merge(const approx_count_distinct_agg& o) { seen.insert(o.seen.begin(), o.seen.end()); }
  R result() const { return conv<R>(int64_t(seen.size())); }
};

template <class R, class A> struct bit_agg {
  int op = 0; // 0 and, 1 or, 2 xor
  std::optional<A> acc;
  bit_agg() = default;
  explicit bit_agg(int o) : op(o) {}
  template <class X> void add(const X& x) {
    if (is_null(x))
      return;
    A v = conv<A>(val(x));
    if (!acc)
      acc = v;
    else
      acc = A(op == 0 ? (*acc & v) : op == 1 ? (*acc | v) : (*acc ^ v));
  }
  void merge(const bit_agg& o) {
    if (o.acc)
      add(*o.acc);
  }
  R result() const { return conv<R>(acc); }
};

// sum / avg / string_agg as states, for their DISTINCT forms.
template <class R, class A> struct sum_agg {
  sum_acc_t<A> acc{};
  int64_t n = 0;
  template <class X> void add(const X& x) {
    if (!is_null(x)) {
      acc_add(acc, val(x));
      ++n;
    }
  }
  void merge(const sum_agg& o) {
    acc_add(acc, o.acc);
    n += o.n;
  }
  R result() const { return n ? conv<R>(sum_out<res_t<R>>(acc)) : R{}; }
};
template <class R, class A> struct avg_agg {
  sum_acc_t<A> acc{};
  int64_t n = 0;
  template <class X> void add(const X& x) {
    if (!is_null(x)) {
      acc_add(acc, val(x));
      ++n;
    }
  }
  void merge(const avg_agg& o) {
    acc_add(acc, o.acc);
    n += o.n;
  }
  R result() const { return n ? conv<R>(avg_out(acc, n)) : R{}; }
};
template <class R, class A> struct string_agg_agg {
  std::string sep = ",", s;
  bool any = false;
  string_agg_agg() = default;
  explicit string_agg_agg(std::string_view sp) : sep(sp) {}
  template <class X> void add(const X& x) {
    if (is_null(x))
      return;
    if (any)
      s += sep;
    s += val(x);
    any = true;
  }
  void merge(const string_agg_agg& o) {
    if (!o.any)
      return;
    if (any)
      s += sep;
    s += o.s;
    any = true;
  }
  R result() const { return any ? conv<R>(s) : R{}; }
};

// The DISTINCT form of an aggregate: each distinct non-NULL argument tuple
// is passed on once, in the order first seen.
// RANGE frames with offsets: keys widened so that `key ± offset` cannot
// overflow (integers and decimals to __int128, dates to timestamps).
template <class T> auto range_key(const T& x) {
  if constexpr (std::is_integral_v<T>)
    return __int128(x);
  else if constexpr (is_dec_v<T>)
    return x.v;
  else if constexpr (std::is_same_v<T, Date>)
    return Timestamp(x);
  else
    return x;
}
template <class K, class O> auto range_shift(const K& k, const O& off, bool up) {
  return up ? k + off : k - off;
}
// The first row in [lo, hi) of keys sorted in `desc` order whose key is at
// `b` or past it (`strict`: past it).
template <class F, class B>
size_t range_seek(size_t lo, size_t hi, F key, const B& b, bool desc, bool strict) {
  while (lo < hi) {
    size_t m = lo + (hi - lo) / 2;
    auto k = key(m);
    bool before = desc ? (strict ? !(k < b) : b < k) : (strict ? !(b < k) : k < b);
    if (before)
      lo = m + 1;
    else
      hi = m;
  }
  return lo;
}

// An aggregate over its rows in ORDER BY order: rows (keys, arguments) are
// buffered and sorted when the result is taken. Bit j of Desc / NullsFirst
// is key j's direction / NULL placement.
template <class Inner, uint64_t Desc, uint64_t NullsFirst, class Keys, class... A>
struct ordered_agg {
  Inner proto;
  std::vector<std::pair<Keys, std::tuple<A...>>> rows;
  ordered_agg() = default;
  template <class P, class... Ps>
  explicit ordered_agg(P&& p, Ps&&... ps) : proto(std::forward<P>(p), std::forward<Ps>(ps)...) {}
  template <class... X> void add(Keys k, const X&... x) {
    rows.emplace_back(std::move(k), std::tuple<A...>(x...));
  }
  void merge(const ordered_agg& o) { rows.insert(rows.end(), o.rows.begin(), o.rows.end()); }
  template <size_t... I>
  static bool less(const Keys& a, const Keys& b, std::index_sequence<I...>) {
    int c = 0;
    ((c = c ? c : cmp(std::get<I>(a), std::get<I>(b), bool(Desc >> I & 1), bool(NullsFirst >> I & 1))), ...);
    return c < 0;
  }
  auto result() const {
    std::vector<const std::pair<Keys, std::tuple<A...>>*> order;
    order.reserve(rows.size());
    for (const auto& r : rows)
      order.push_back(&r);
    std::stable_sort(order.begin(), order.end(), [](const auto* a, const auto* b) {
      return less(a->first, b->first, std::make_index_sequence<std::tuple_size_v<Keys>>{});
    });
    Inner s = proto;
    for (const auto* r : order)
      std::apply([&](const auto&... v) { s.add(v...); }, r->second);
    return s.result();
  }
};

template <class Inner, class... A> struct distinct_agg {
  Inner inner;
  FlatSet<std::tuple<A...>> seen;
  // The distinct tuples in the order first seen (for merging).
  std::vector<std::tuple<A...>> order;
  distinct_agg() = default;
  template <class P, class... Ps>
  explicit distinct_agg(P&& p, Ps&&... ps) : inner(std::forward<P>(p), std::forward<Ps>(ps)...) {}
  template <class... X> void add(const X&... x) {
    if ((is_null(x) || ...))
      return;
    if (seen.emplace(conv<A>(val(x))...).second) {
      order.emplace_back(conv<A>(val(x))...);
      inner.add(val(x)...);
    }
  }
  void merge(const distinct_agg& o) {
    for (const auto& t : o.order)
      if (seen.insert(t).second) {
        order.push_back(t);
        std::apply([&](const auto&... v) { inner.add(v...); }, t);
      }
  }
  auto result() const { return inner.result(); }
};
// DISTINCT that keeps NULL as a value (list(DISTINCT x)).
template <class Inner, class A> struct distinct_null_agg {
  Inner inner;
  FlatSet<std::optional<A>> seen;
  std::vector<std::optional<A>> order;
  distinct_null_agg() = default;
  template <class P, class... Ps>
  explicit distinct_null_agg(P&& p, Ps&&... ps) : inner(std::forward<P>(p), std::forward<Ps>(ps)...) {}
  template <class X> void add(const X& x) {
    std::optional<A> k;
    if (!is_null(x))
      k = conv<A>(val(x));
    if (seen.insert(k).second) {
      order.push_back(k);
      inner.add(k);
    }
  }
  void merge(const distinct_null_agg& o) {
    for (const auto& t : o.order)
      if (seen.insert(t).second) {
        order.push_back(t);
        inner.add(t);
      }
  }
  auto result() const { return inner.result(); }
};

} // namespace castql

#endif // CASTQL_RUNTIME_HPP
