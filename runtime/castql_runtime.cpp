// castql runtime: the out-of-line part (see castql_runtime.hpp).
#include "castql_runtime.hpp"
#include <cerrno>
#include <cstring>
#include <ctime>
#include <mutex>
#include <fcntl.h>
#if defined(__SSE2__)
#include <immintrin.h>
#endif
#include <sys/mman.h>
#include <sys/stat.h>
#include <dirent.h>
#include <spawn.h>
#include <sys/wait.h>
#include <map>
extern char** environ;
#include <unistd.h>

namespace castql {

thread_local bool Speculative::on = false;

static int g_argc = 0;
static char** g_argv = nullptr;

void set_args(int argc, char** argv) {
  g_argc = argc;
  g_argv = argv;
}

void reserve_static_tls() {
#ifdef __linux__
  // libpq (through Kerberos and SELinux) needs more static TLS than a
  // static program keeps for dlopen; glibc reads the tunable only when a
  // program starts, so the program starts again with it.
  const char* t = ::getenv("GLIBC_TUNABLES");
  if (!g_argv || (t && std::strstr(t, "glibc.rtld.optional_static_tls")))
    return;
  std::string v = t && *t ? std::string(t) + ":" : std::string();
  v += "glibc.rtld.optional_static_tls=16384";
  ::setenv("GLIBC_TUNABLES", v.c_str(), 1);
  ::execv("/proc/self/exe", g_argv);
  // If that fails, go on: loading libpq may still work.
#endif
}

// ---------------------------------------------------------------- scripts

static Script* g_script = nullptr;

Script::Script(std::vector<std::pair<std::string, std::string>> tables) {
  for (auto& [path, name] : tables) {
    struct stat st;
    bool e = ::stat(path.c_str(), &st) == 0;
    t_.push_back(Table{path, name, path, "", e, e, {}});
  }
  g_script = this;
}

Script::~Script() {
  if (g_script == this)
    g_script = nullptr;
}

bool Script::create(size_t t, bool replace, bool if_not_exists) {
  Table& x = t_[t];
  if (x.exists) {
    if (if_not_exists)
      return false;
    if (!replace)
      fail("Catalog Error: Table with name \"" + x.name + "\" already exists!");
  }
  return true;
}

void Script::need(size_t t) {
  if (!t_[t].exists)
    fail("Catalog Error: Table with name " + t_[t].name + " does not exist!");
}

const char* Script::stage(size_t t, size_t step) {
  // `dir/.name.sN.ext`: hidden, with the file's extension (its format).
  Table& x = t_[t];
  size_t slash = x.path.rfind('/');
  std::string dir = slash == std::string::npos ? "" : x.path.substr(0, slash + 1);
  std::string base = x.path.substr(dir.size());
  size_t dot = base.rfind('.');
  std::string ext = dot == std::string::npos ? "" : base.substr(dot);
  std::string stem = base.substr(0, base.size() - ext.size());
  x.pending = dir + "." + stem + ".s" + std::to_string(step) + ext;
  return x.pending.c_str();
}

void Script::staged(size_t t) {
  Table& x = t_[t];
  x.cur = x.pending;
  x.exists = true;
  x.staged.push_back(x.pending);
}

void Script::drop(size_t t, bool if_exists) {
  Table& x = t_[t];
  if (!x.exists) {
    if (!if_exists)
      fail("Catalog Error: Table with name " + x.name + " does not exist!");
    return;
  }
  x.exists = false;
  x.cur = x.path;
}

void Script::commit() {
  for (Table& x : t_) {
    if (x.exists && x.cur != x.path) {
      if (::rename(x.cur.c_str(), x.path.c_str()) != 0)
        fail(x.path + ": " + std::strerror(errno));
    } else if (!x.exists && x.existed) {
      if (::unlink(x.path.c_str()) != 0 && errno != ENOENT)
        fail(x.path + ": " + std::strerror(errno));
    }
    for (const std::string& s : x.staged)
      if (!(x.exists && s == x.cur))
        ::unlink(s.c_str());
    if (x.exists)
      x.cur = x.path;
    x.existed = x.exists;
    x.staged.clear();
  }
}

void Script::abandon() {
  for (Table& x : t_) {
    for (const std::string& s : x.staged)
      ::unlink(s.c_str());
    if (!x.pending.empty())
      ::unlink(x.pending.c_str());
  }
}

const char* Script::path(size_t t) const {
  const Table& x = t_[t];
  if (!x.exists)
    fail("Catalog Error: Table with name " + x.name + " does not exist!");
  return x.cur.c_str();
}

const char* table_path(size_t t) {
  return g_script->path(t);
}

void retry_sequential(const std::string& why) {
  if (threads() > 1 && g_argv) {
    // Replaces the whole process (all threads); outputs are reopened.
    ::setenv("CASTQL_THREADS", "1", 1);
    ::execv("/proc/self/exe", g_argv);
  }
  if (g_script)
    g_script->abandon();
  std::fprintf(stderr, "error: %s\n", why.c_str());
  std::fflush(nullptr);
  std::_Exit(1);
}

void fail(const std::string& msg) {
  if (Speculative::on)
    retry_sequential(msg);
  if (g_script)
    g_script->abandon();
  std::fprintf(stderr, "error: %s\n", msg.c_str());
  // Other threads may still run: no exit handlers or destructors.
  std::fflush(nullptr);
  std::_Exit(1);
}

static size_t env_size(const char* name, size_t dflt) {
  const char* v = std::getenv(name);
  if (!v || !*v)
    return dflt;
  char* end;
  unsigned long long n = std::strtoull(v, &end, 10);
  return *end ? dflt : size_t(n);
}

void parallel_run(size_t n, void (*f)(void* ctx, size_t t), void* ctx) {
  if (n <= 1) {
    f(ctx, 0);
    return;
  }
  std::vector<std::thread> ts;
  ts.reserve(n - 1);
  for (size_t t = 1; t < n; ++t)
    ts.emplace_back(f, ctx, t);
  f(ctx, 0);
  for (auto& t : ts)
    t.join();
}

CASTQL_RADIX_SORT_KEYS(1)
CASTQL_RADIX_SORT_KEYS(2)
CASTQL_RADIX_SORT_KEYS(3)
CASTQL_RADIX_SORT_KEYS(4)

void sort_by_seq(std::pair<uint64_t, void*>* p, size_t n) {
  key_sort<1, true>(
      p, n, [](const auto& r, uint64_t* o) { *o = r.first; },
      [](const auto& a, const auto& b) { return a.first < b.first; }, threads());
}

size_t threads() {
  static const size_t n = [] {
    size_t hw = std::thread::hardware_concurrency();
    size_t t = env_size("CASTQL_THREADS", hw ? hw : 1);
    return std::clamp<size_t>(t, 1, 256);
  }();
  return n;
}

size_t agg_local_max() {
  static const size_t n = std::max<size_t>(1, env_size("CASTQL_AGG_LOCAL_MAX", size_t(1) << 15));
  return n;
}

size_t min_part_bytes() {
  static const size_t n = std::max<size_t>(1, env_size("CASTQL_MIN_PART_BYTES", size_t(1) << 20));
  return n;
}

// Fast path for values with few decimals (most data): if v == m / 10^k for
// the smallest k, with m an integer below 2^53, then "m with k decimals" is
// the shortest text that reads back as v (m / 10^k is exactly what reading
// it computes, as 10^k is exact and the division correctly rounded), which
// is what std::to_chars prints, when fixed notation is not longer than
// scientific. Returns 0 if it does not apply.
static size_t format_double_fast(double v, char* buf) {
  static constexpr double P[11] = {1, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10};
  static constexpr uint64_t U[20] = {1ULL, 10ULL, 100ULL, 1000ULL, 10000ULL, 100000ULL, 1000000ULL, 10000000ULL,
                                     100000000ULL, 1000000000ULL, 10000000000ULL, 100000000000ULL,
                                     1000000000000ULL, 10000000000000ULL, 100000000000000ULL,
                                     1000000000000000ULL, 10000000000000000ULL, 100000000000000000ULL,
                                     1000000000000000000ULL, 10000000000000000000ULL};
  double a = std::fabs(v);
  if (!(a >= 1e-3 && a < 1e15))
    return 0;
  // The smallest k with v == m / 10^k for an integer m < 2^53.
  int k = 0;
  double m;
  for (;; ++k) {
    if (k > 10)
      return 0;
    double s = a * P[k];
    if (s >= 9007199254740992.0)
      return 0;
    m = std::nearbyint(s);
    // m / p == a needs s within a few ulps of m: test that first, as it
    // saves the division for most k.
    if (std::fabs(s - m) <= s * 1e-15 && m / P[k] == a)
      break;
  }
  uint64_t mi = uint64_t(m);
  // Digits of m, significant digits (m has trailing zeros only if k is
  // 0), and the decimal exponent of v.
  int t = ((63 - __builtin_clzll(mi | 1)) * 1233) >> 12;
  int nd = t + 1 - (mi < U[t]);
  int sig = nd;
  if (k == 0)
    for (uint64_t x = mi; sig > 1 && x % 10 == 0; x /= 10)
      --sig;
  int exp10 = nd - 1 - k;
  int ae = exp10 < 0 ? -exp10 : exp10;
  int sci = (sig == 1 ? 1 : sig + 1) + 2 + (ae >= 100 ? 3 : 2);
  int fixed = exp10 >= 0 ? nd + (k ? k + 1 : 0) : k + 2;
  if (fixed > sci)
    return 0;
  // Integer part, '.', then the k fraction digits (or "0").
  char* o = buf;
  if (v < 0)
    *o++ = '-';
  uint64_t ip = mi / U[k], fp = mi - ip * U[k];
  o = std::to_chars(o, o + 24, ip).ptr;
  *o++ = '.';
  if (k == 0) {
    *o++ = '0';
  } else {
    for (int j = k; j-- > 0; fp /= 10)
      o[j] = char('0' + fp % 10);
    o += k;
  }
  return size_t(o - buf);
}

// Shortest round-trip text of v, as a DOUBLE prints: fixed notation
// when it is no longer than scientific, with ".0" on whole numbers.
size_t format_double(double v, char* buf, size_t cap) {
  if (size_t n = format_double_fast(v, buf))
    return n;
  auto r = std::to_chars(buf, buf + cap - 2, v);
  size_t n = r.ptr - buf;
  if (std::isfinite(v) && !std::memchr(buf, '.', n) && !std::memchr(buf, 'e', n)) {
    buf[n++] = '.';
    buf[n++] = '0';
  }
  return n;
}

std::string to_text(double v) {
  char buf[64];
  return std::string(buf, format_double(v, buf, sizeof buf));
}

Date make_date_checked(int64_t y, int64_t m, int64_t d) {
  if (m < 1 || m > 12 || d < 1 || d > days_in_month(y, m))
    fail("Conversion Error: Date out of range: " + std::to_string(y) + "-" +
         std::to_string(m) + "-" + std::to_string(d));
  return Date{int32_t(days_from_civil(y, m, d))};
}

std::string i128_text(__int128 v) {
  char buf[48];
  char* p = buf + sizeof buf;
  bool neg = v < 0;
  unsigned __int128 u = neg ? -(unsigned __int128)v : (unsigned __int128)v;
  do {
    *--p = char('0' + int(u % 10));
    u /= 10;
  } while (u);
  if (neg)
    *--p = '-';
  return std::string(p, buf + sizeof buf);
}

void put_date(std::string& s, int64_t days) {
  Civil c = civil_from_days(days);
  if (c.y >= 0 && c.y <= 9999) {
    put2(s, c.y / 100);
    put2(s, c.y % 100);
  } else {
    s += std::to_string(c.y < 0 ? 1 - c.y : c.y);
  }
  s.push_back('-');
  put2(s, c.m);
  s.push_back('-');
  put2(s, c.d);
  if (c.y < 0)
    s += " (BC)";
}

void put_time(std::string& s, int64_t us) {
  int64_t h = us / (3600 * MICROS_PER_SEC);
  if (h >= 100)
    s += std::to_string(h);
  else
    put2(s, h);
  s.push_back(':');
  put2(s, us / (60 * MICROS_PER_SEC) % 60);
  s.push_back(':');
  put2(s, us / MICROS_PER_SEC % 60);
  int64_t f = us % MICROS_PER_SEC;
  if (f) {
    char b[8];
    std::snprintf(b, sizeof b, "%06lld", (long long)f);
    size_t n = 6;
    while (b[n - 1] == '0')
      --n;
    s.push_back('.');
    s.append(b, n);
  }
}

std::string to_text(Date d) {
  std::string s;
  put_date(s, d.days);
  return s;
}

std::string to_text(Timestamp t) {
  std::string s;
  put_date(s, ts_days(t));
  s.push_back(' ');
  put_time(s, ts_time(t));
  return s;
}

std::string to_text(const Interval& i) {
  std::string s;
  auto part = [&](int64_t n, const char* unit) {
    if (!n)
      return;
    if (!s.empty())
      s.push_back(' ');
    s += std::to_string(n);
    s.push_back(' ');
    s += unit;
    if (n != 1 && n != -1)
      s.push_back('s');
  };
  part(i.months / 12, "year");
  part(i.months % 12, "month");
  part(i.days, "day");
  if (i.micros || s.empty()) {
    if (!s.empty())
      s.push_back(' ');
    if (i.micros < 0)
      s.push_back('-');
    put_time(s, i.micros < 0 ? -i.micros : i.micros);
  }
  return s;
}

bool parse_date(std::string_view s, Date& out) {
  s = trim_ws(s);
  size_t a = s.find('-');
  if (a != 4)
    return false;
  size_t b = s.find('-', a + 1);
  if (b == std::string_view::npos)
    return false;
  int64_t y, m, d;
  if (!parse_digits(s.substr(0, a), y) || !parse_digits(s.substr(a + 1, b - a - 1), m) ||
      !parse_digits(s.substr(b + 1), d))
    return false;
  if (m < 1 || m > 12 || d < 1 || d > days_in_month(y, m))
    return false;
  out = Date{int32_t(days_from_civil(y, m, d))};
  return true;
}

bool parse_seconds(std::string_view s, int64_t& out, size_t max_frac) {
  size_t dot = s.find('.');
  int64_t sec;
  if (!parse_digits(s.substr(0, dot), sec))
    return false;
  int64_t f = 0;
  if (dot != std::string_view::npos) {
    std::string_view fr = s.substr(dot + 1);
    if (fr.empty() || fr.size() > max_frac)
      return false;
    for (size_t i = 0; i < 6; ++i) {
      char c = i < fr.size() ? fr[i] : '0';
      if (c < '0' || c > '9')
        return false;
      f = f * 10 + (c - '0');
    }
    for (size_t i = 6; i < fr.size(); ++i)
      if (fr[i] < '0' || fr[i] > '9')
        return false;
  }
  out = sec * MICROS_PER_SEC + f;
  return true;
}

bool parse_timestamp(std::string_view s, Timestamp& out) {
  s = trim_ws(s);
  size_t sp = s.find_first_of(" T");
  Date d;
  if (!parse_date(s.substr(0, sp), d))
    return false;
  int64_t us = 0;
  if (sp != std::string_view::npos) {
    std::string_view t = trim_ws(s.substr(sp + 1));
    size_t c1 = t.find(':');
    if (c1 == std::string_view::npos)
      return false;
    size_t c2 = t.find(':', c1 + 1);
    int64_t h, mi, sec = 0;
    if (!parse_digits(t.substr(0, c1), h) ||
        !parse_digits(t.substr(c1 + 1, c2 == std::string_view::npos ? t.npos : c2 - c1 - 1), mi))
      return false;
    if (c2 != std::string_view::npos && !parse_seconds(t.substr(c2 + 1), sec, SIZE_MAX))
      return false;
    if (h > 23 || mi > 59 || sec >= 60 * MICROS_PER_SEC)
      return false;
    us = (h * 3600 + mi * 60) * MICROS_PER_SEC + sec;
  }
  out = Timestamp(int64_t(d.days) * MICROS_PER_DAY + us);
  return true;
}

bool parse_time(std::string_view s, Time& out) {
  s = trim_ws(s);
  Timestamp t;
  if (s.find('-') != std::string_view::npos) {
    if (!parse_timestamp(s, t))
      return false;
    out = Time{ts_time(t)};
    return true;
  }
  std::string buf = "1970-01-01 ";
  buf.append(s);
  if (parse_timestamp(buf, t)) {
    out = Time{t.micros};
    return true;
  }
  // 24:00:00 (with zero minutes, seconds and fraction) is the end of the day.
  if (s.substr(0, 3) == "24:") {
    buf = "1970-01-01 00:";
    buf.append(s.substr(3));
    if (parse_timestamp(buf, t) && t.micros == 0) {
      out = Time{MICROS_PER_DAY};
      return true;
    }
  }
  return false;
}

std::string to_text(Time t) {
  std::string s;
  put_time(s, t.micros);
  return s;
}

// ------------------------------------------------------------ time zones

// A zone from the tz database (TZif files under /usr/share/zoneinfo):
// UTC offsets changing at transition instants, and after the last one a
// POSIX TZ rule (the file's footer).
struct Rule {
  // A POSIX TZ string: standard offset, and optionally a DST offset with
  // the (local) instants it starts and ends each year.
  int32_t std_off = 0, dst_off = 0;
  bool has_dst = false;
  struct When {
    char kind = 'M'; // 'J' (1..365, no Feb 29), 'N' (0..365), 'M' (month.week.day)
    int m = 0, w = 0, d = 0, n = 0;
    int32_t secs = 7200; // local time of day
  } start, end;
};

struct Zone {
  std::string name;
  std::vector<int64_t> trans;    // UTC seconds
  std::vector<uint8_t> idx;      // type of each transition
  std::vector<int32_t> offs;     // offset of each type
  int32_t first_off = 0;         // before the first transition
  bool has_rule = false;
  Rule rule;
};

namespace {

// Parses a POSIX TZ string ("CET-1CEST,M3.5.0,M10.5.0/3"); POSIX offsets
// are west of UTC.
bool parse_rule(std::string_view s, Rule& r) {
  size_t i = 0;
  auto name = [&]() {
    if (i < s.size() && s[i] == '<') {
      size_t e = s.find('>', i);
      if (e == s.npos)
        return false;
      i = e + 1;
      return true;
    }
    size_t b = i;
    while (i < s.size() && std::isalpha((unsigned char)s[i]))
      ++i;
    return i - b >= 3;
  };
  auto num = [&](int& v) {
    size_t b = i;
    v = 0;
    while (i < s.size() && s[i] >= '0' && s[i] <= '9')
      v = v * 10 + (s[i++] - '0');
    return i > b;
  };
  auto hms = [&](int32_t& out) {
    int sign = 1;
    if (i < s.size() && (s[i] == '+' || s[i] == '-'))
      sign = s[i++] == '-' ? -1 : 1;
    int h, m = 0, sec = 0;
    if (!num(h))
      return false;
    if (i < s.size() && s[i] == ':') {
      ++i;
      num(m);
      if (i < s.size() && s[i] == ':') {
        ++i;
        num(sec);
      }
    }
    out = sign * (h * 3600 + m * 60 + sec);
    return true;
  };
  auto when = [&](Rule::When& w) {
    if (i < s.size() && s[i] == 'M') {
      ++i;
      w.kind = 'M';
      if (!num(w.m) || i >= s.size() || s[i++] != '.' || !num(w.w) || i >= s.size() || s[i++] != '.' ||
          !num(w.d))
        return false;
    } else if (i < s.size() && s[i] == 'J') {
      ++i;
      w.kind = 'J';
      if (!num(w.n))
        return false;
    } else {
      w.kind = 'N';
      if (!num(w.n))
        return false;
    }
    w.secs = 7200;
    if (i < s.size() && s[i] == '/') {
      ++i;
      if (!hms(w.secs))
        return false;
    }
    return true;
  };
  int32_t off;
  if (!name() || !hms(off))
    return false;
  r.std_off = -off;
  if (i == s.size())
    return true;
  if (!name())
    return false;
  r.has_dst = true;
  r.dst_off = r.std_off + 3600;
  if (i < s.size() && s[i] != ',') {
    if (!hms(off))
      return false;
    r.dst_off = -off;
  }
  if (i >= s.size()) {
    // No rule given: the US rules.
    r.start = {'M', 3, 2, 0, 0, 7200};
    r.end = {'M', 11, 1, 0, 0, 7200};
    return true;
  }
  if (s[i++] != ',' || !when(r.start) || i >= s.size() || s[i++] != ',' || !when(r.end))
    return false;
  return i == s.size();
}

// Days since 1970-01-01 of a rule's day in year y.
int64_t rule_day(const Rule::When& w, int64_t y) {
  bool leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
  switch (w.kind) {
  case 'J':
    return days_from_civil(y, 1, 1) + w.n - 1 + (leap && w.n >= 60 ? 1 : 0);
  case 'N':
    return days_from_civil(y, 1, 1) + w.n;
  default: {
    int64_t first = days_from_civil(y, w.m, 1);
    // 1970-01-01 was a Thursday (4).
    int64_t wd = ((first + 4) % 7 + 7) % 7;
    int64_t d = first + ((w.d - wd) % 7 + 7) % 7 + int64_t(w.w - 1) * 7;
    int64_t last = first + days_in_month(y, w.m) - 1;
    while (d > last)
      d -= 7;
    return d;
  }
  }
}

int32_t rule_offset(const Rule& r, int64_t utc) {
  if (!r.has_dst)
    return r.std_off;
  int64_t y = civil_from_days(floordiv(utc + r.std_off, 86400)).y;
  // DST starts at local standard time `start.secs`, ends at local DST time.
  int64_t s = rule_day(r.start, y) * 86400 + r.start.secs - r.std_off;
  int64_t e = rule_day(r.end, y) * 86400 + r.end.secs - r.dst_off;
  bool dst = s < e ? (utc >= s && utc < e) : !(utc >= e && utc < s);
  return dst ? r.dst_off : r.std_off;
}

struct Reader {
  const uint8_t* p;
  const uint8_t* end;
  bool ok = true;
  uint64_t be(int n) {
    if (end - p < n) {
      ok = false;
      return 0;
    }
    uint64_t v = 0;
    for (int i = 0; i < n; ++i)
      v = v << 8 | *p++;
    return v;
  }
};

bool load_tzif(const std::string& data, Zone& z) {
  Reader r{(const uint8_t*)data.data(), (const uint8_t*)data.data() + data.size()};
  auto header = [&](uint64_t c[6], int& ver) {
    if (r.end - r.p < 44 || std::memcmp(r.p, "TZif", 4) != 0)
      return false;
    ver = r.p[4] ? r.p[4] - '0' : 1;
    r.p += 20;
    for (int i = 0; i < 6; ++i)
      c[i] = r.be(4);
    return r.ok;
  };
  // counts: isutcnt, isstdcnt, leapcnt, timecnt, typecnt, charcnt
  uint64_t c[6];
  int ver;
  if (!header(c, ver))
    return false;
  int tsize = 4;
  if (ver >= 2) {
    // Skip the 32-bit block.
    size_t skip = c[3] * 5 + c[4] * 6 + c[5] + c[2] * 8 + c[1] + c[0];
    if (size_t(r.end - r.p) < skip)
      return false;
    r.p += skip;
    if (!header(c, ver))
      return false;
    tsize = 8;
  }
  z.trans.resize(c[3]);
  for (auto& t : z.trans)
    t = tsize == 8 ? int64_t(r.be(8)) : int64_t(int32_t(r.be(4)));
  z.idx.resize(c[3]);
  for (auto& i : z.idx)
    i = uint8_t(r.be(1));
  z.offs.resize(c[4]);
  for (auto& o : z.offs) {
    o = int32_t(r.be(4));
    r.be(2);
  }
  if (!r.ok || z.offs.empty())
    return false;
  for (uint8_t i : z.idx)
    if (i >= z.offs.size())
      return false;
  z.first_off = z.offs[0];
  r.p += c[5] + c[2] * (tsize + 4) + c[1] + c[0];
  if (tsize == 8 && r.p < r.end && *r.p == '\n') {
    const char* b = (const char*)r.p + 1;
    const char* e = (const char*)std::memchr(b, '\n', (const char*)r.end - b);
    if (e && e > b)
      z.has_rule = parse_rule(std::string_view(b, e - b), z.rule);
  }
  return true;
}

bool read_file(const std::string& path, std::string& out) {
  FILE* f = std::fopen(path.c_str(), "rb");
  if (!f)
    return false;
  char buf[65536];
  size_t n;
  while ((n = std::fread(buf, 1, sizeof buf, f)) > 0)
    out.append(buf, n);
  std::fclose(f);
  return true;
}

bool valid_zone_name(std::string_view n) {
  if (n.empty() || n.front() == '/' || n.find("..") != n.npos)
    return false;
  for (char ch : n)
    if (!(std::isalnum((unsigned char)ch) || ch == '/' || ch == '_' || ch == '-' || ch == '+'))
      return false;
  return true;
}

std::unique_ptr<Zone> make_utc() {
  auto z = std::make_unique<Zone>();
  z->name = "UTC";
  z->offs = {0};
  return z;
}

std::unique_ptr<Zone> load_zone(std::string_view name) {
  if (name == "UTC" || name == "utc" || name == "Etc/UTC" || name == "GMT" || name == "Z")
    return make_utc();
  if (!valid_zone_name(name))
    return nullptr;
  const char* dirs[] = {std::getenv("TZDIR"), "/usr/share/zoneinfo", "/usr/lib/zoneinfo",
                        "/usr/share/lib/zoneinfo"};
  for (const char* d : dirs) {
    if (!d)
      continue;
    std::string data;
    if (!read_file(std::string(d) + "/" + std::string(name), data))
      continue;
    auto z = std::make_unique<Zone>();
    z->name = std::string(name);
    if (load_tzif(data, *z))
      return z;
  }
  return nullptr;
}

std::mutex zones_mu;

} // namespace

const Zone& local_zone() {
  static const Zone* z = [] {
    std::unique_ptr<Zone> r;
    if (const char* tz = std::getenv("TZ"); tz && *tz) {
      std::string_view s = tz;
      if (s[0] == ':')
        s.remove_prefix(1);
      r = load_zone(s);
      if (!r) {
        // A POSIX rule ("CET-1CEST,M3.5.0,M10.5.0/3").
        r = std::make_unique<Zone>();
        r->name = std::string(s);
        r->offs = {0};
        if (parse_rule(s, r->rule)) {
          r->has_rule = true;
          r->first_off = r->rule.std_off;
        } else {
          r = make_utc();
        }
      }
    } else {
      std::string data;
      if (read_file("/etc/localtime", data)) {
        r = std::make_unique<Zone>();
        if (!load_tzif(data, *r))
          r = make_utc();
        else {
          char buf[4096];
          ssize_t n = readlink("/etc/localtime", buf, sizeof buf - 1);
          std::string_view link(buf, n > 0 ? size_t(n) : 0);
          size_t k = link.find("zoneinfo/");
          r->name = k == link.npos ? "localtime" : std::string(link.substr(k + 9));
        }
      } else {
        r = make_utc();
      }
    }
    return r.release();
  }();
  return *z;
}

const Zone* find_zone(std::string_view name) {
  static std::unordered_map<std::string, std::unique_ptr<Zone>> cache;
  std::lock_guard<std::mutex> g(zones_mu);
  auto it = cache.find(std::string(name));
  if (it == cache.end())
    it = cache.emplace(std::string(name), load_zone(name)).first;
  return it->second.get();
}

const std::string& zone_name(const Zone& z) { return z.name; }

int32_t zone_offset(const Zone& z, int64_t utc) {
  if (z.trans.empty() || utc < z.trans.front())
    return z.trans.empty() && z.has_rule ? rule_offset(z.rule, utc) : z.first_off;
  if (utc >= z.trans.back() && z.has_rule)
    return rule_offset(z.rule, utc);
  size_t i = std::upper_bound(z.trans.begin(), z.trans.end(), utc) - z.trans.begin() - 1;
  return z.offs[z.idx[i]];
}

int64_t zone_utc(const Zone& z, int64_t local_us) {
  int64_t local = floordiv(local_us, MICROS_PER_SEC);
  int64_t frac = local_us - local * MICROS_PER_SEC;
  // The offsets in effect a day before and after (changes are rarer).
  int32_t before = zone_offset(z, local - 86400), after = zone_offset(z, local + 86400);
  int64_t u1 = local - before, u2 = local - after;
  bool ok1 = zone_offset(z, u1) == before, ok2 = zone_offset(z, u2) == after;
  int64_t u;
  if (ok1 && ok2)
    u = std::max(u1, u2); // repeated: the later instance
  else if (ok1)
    u = u1;
  else if (ok2)
    u = u2;
  else
    u = u1; // skipped: the offset before the change
  return u * MICROS_PER_SEC + frac;
}

namespace {
void put_offset(std::string& s, int32_t off) {
  s.push_back(off < 0 ? '-' : '+');
  int32_t a = off < 0 ? -off : off;
  char b[16];
  std::snprintf(b, sizeof b, "%02d", a / 3600);
  s += b;
  if (a % 3600) {
    std::snprintf(b, sizeof b, ":%02d", a / 60 % 60);
    s += b;
    if (a % 60) {
      std::snprintf(b, sizeof b, ":%02d", a % 60);
      s += b;
    }
  }
}
} // namespace

std::string to_text(TimestampTz t) {
  int32_t off = zone_offset(local_zone(), floordiv(t.micros, MICROS_PER_SEC));
  std::string s = to_text(Timestamp(t.micros + int64_t(off) * MICROS_PER_SEC));
  put_offset(s, off);
  return s;
}

// A trailing UTC offset ("+01", "-05:30", "+0130", "Z") or zone name.
bool parse_timestamptz(std::string_view s, TimestampTz& out) {
  s = trim_ws(s);
  Timestamp t;
  if (parse_timestamp(s, t)) {
    out = from_local(t);
    return true;
  }
  // A zone name after a space ("2024-01-01 00:00:00 America/New_York").
  size_t sp = s.rfind(' ');
  if (sp != s.npos && sp > 10) {
    std::string_view zn = s.substr(sp + 1);
    if (!zn.empty() && std::isalpha((unsigned char)zn[0]) && parse_timestamp(s.substr(0, sp), t)) {
      const Zone* z = find_zone(zn);
      if (!z)
        return false;
      out = TimestampTz(zone_utc(*z, t.micros));
      return true;
    }
  }
  if (!s.empty() && (s.back() == 'Z' || s.back() == 'z')) {
    if (!parse_timestamp(trim_ws(s.substr(0, s.size() - 1)), t))
      return false;
    out = TimestampTz(t.micros);
    return true;
  }
  // The offset's sign comes after the time's first ':'.
  size_t colon = s.find(':');
  if (colon == s.npos)
    return false;
  size_t sg = s.find_first_of("+-", colon);
  if (sg == s.npos)
    return false;
  std::string_view o = s.substr(sg + 1);
  int64_t h = 0, m = 0, sec = 0;
  auto dig = [](std::string_view v, int64_t& x) {
    if (v.empty() || v.size() > 2)
      return false;
    x = 0;
    for (char ch : v) {
      if (ch < '0' || ch > '9')
        return false;
      x = x * 10 + (ch - '0');
    }
    return true;
  };
  size_t c1 = o.find(':');
  if (c1 == o.npos) {
    if (o.size() == 4) {
      if (!dig(o.substr(0, 2), h) || !dig(o.substr(2), m))
        return false;
    } else if (!dig(o, h)) {
      return false;
    }
  } else {
    size_t c2 = o.find(':', c1 + 1);
    if (!dig(o.substr(0, c1), h) ||
        !dig(o.substr(c1 + 1, c2 == o.npos ? o.npos : c2 - c1 - 1), m) ||
        (c2 != o.npos && !dig(o.substr(c2 + 1), sec)))
      return false;
  }
  if (h > 23 || m > 59 || sec > 59)
    return false;
  if (!parse_timestamp(trim_ws(s.substr(0, sg)), t))
    return false;
  int64_t off = (h * 3600 + m * 60 + sec) * (s[sg] == '-' ? -1 : 1);
  out = TimestampTz(t.micros - off * MICROS_PER_SEC);
  return true;
}

std::string strftime_f::operator()(TimestampTz t, std::string_view f) const {
  // Without %z / %Z, the UTC time is formatted.
  if (f.find("%z") == f.npos && f.find("%Z") == f.npos)
    return (*this)(Timestamp(t.micros), f);
  int32_t off = zone_offset(local_zone(), floordiv(t.micros, MICROS_PER_SEC));
  std::string g;
  for (size_t i = 0; i < f.size(); ++i) {
    if (f[i] == '%' && i + 1 < f.size()) {
      char c = f[++i];
      if (c == 'z')
        put_offset(g, off);
      else if (c == 'Z')
        g += zone_name(local_zone());
      else {
        g.push_back('%');
        g.push_back(c);
      }
      continue;
    }
    g.push_back(f[i]);
  }
  return (*this)(Timestamp(t.micros + int64_t(off) * MICROS_PER_SEC), g);
}

Interval operator-(TimestampTz a, TimestampTz b) {
  if (a < b) {
    Interval r = b - a;
    return Interval{0, -r.days, -r.micros};
  }
  int64_t d = ts_days(to_local(a)) - ts_days(to_local(b));
  auto plus = [&](int64_t n) { return b + Interval{0, int32_t(n), 0}; };
  while (d > 0 && plus(d) > a)
    --d;
  while (plus(d + 1) <= a)
    ++d;
  return Interval{0, int32_t(d), a.micros - plus(d).micros};
}

TimestampTz query_start() {
  static const TimestampTz t = [] {
    timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    return TimestampTz(int64_t(ts.tv_sec) * MICROS_PER_SEC + ts.tv_nsec / 1000);
  }();
  return t;
}

namespace {
const Zone& zone_or_fail(std::string_view z) {
  const Zone* p = find_zone(z);
  if (!p)
    fail("Not implemented Error: Unknown TimeZone '" + std::string(z) + "'!");
  return *p;
}
} // namespace

Timestamp at_zone_f::operator()(std::string_view z, TimestampTz t) const {
  const Zone& zone = zone_or_fail(z);
  return Timestamp(t.micros + int64_t(zone_offset(zone, floordiv(t.micros, MICROS_PER_SEC))) * MICROS_PER_SEC);
}

TimestampTz at_zone_f::operator()(std::string_view z, Timestamp t) const {
  return TimestampTz(zone_utc(zone_or_fail(z), t.micros));
}

TimeTz at_zone_f::operator()(std::string_view z, TimeTz t) const {
  const Zone& zone = zone_or_fail(z);
  int32_t off = zone_offset(zone, floordiv(query_start().micros, MICROS_PER_SEC));
  int64_t us = (t.utc() + int64_t(off) * MICROS_PER_SEC) % MICROS_PER_DAY;
  return TimeTz(us < 0 ? us + MICROS_PER_DAY : us, off);
}

TimestampTz time_bucket_zone_f::operator()(const Interval& w, TimestampTz t, std::string_view z) const {
  const Zone& zone = zone_or_fail(z);
  if (w.months == 0 && w.days == 0 && w.micros > 0) {
    const int64_t origin = zone_utc(zone, int64_t(10961) * MICROS_PER_DAY); // 2000-01-03
    return TimestampTz(origin + floordiv(t.micros - origin, w.micros) * w.micros);
  }
  Timestamp local(t.micros + int64_t(zone_offset(zone, floordiv(t.micros, MICROS_PER_SEC))) * MICROS_PER_SEC);
  return TimestampTz(zone_utc(zone, time_bucket_f{}(w, local).micros));
}

TimeTz timetz_of(TimestampTz t) {
  int32_t off = local_offset(t);
  return TimeTz(ts_time(Timestamp(t.micros + int64_t(off) * MICROS_PER_SEC)), off);
}

std::string to_text(TimeTz t) {
  std::string s;
  put_time(s, t.micros);
  int32_t o = t.offset;
  s += o < 0 ? '-' : '+';
  if (o < 0)
    o = -o;
  char buf[16];
  std::snprintf(buf, sizeof buf, "%02d", o / 3600);
  s += buf;
  if (o % 3600) {
    std::snprintf(buf, sizeof buf, ":%02d", o / 60 % 60);
    s += buf;
    if (o % 60) {
      std::snprintf(buf, sizeof buf, ":%02d", o % 60);
      s += buf;
    }
  }
  return s;
}

// `[YYYY-MM-DD ]HH:MM:SS[.f][ ](Z|±HH[[:]MM[[:]SS]])`; without an offset,
// the session time zone's today.
bool parse_timetz(std::string_view s, TimeTz& out) {
  s = trim_ws(s);
  if (s.size() > 10 && s[4] == '-' && s[7] == '-' && (s[10] == ' ' || s[10] == 'T'))
    s = trim_ws(s.substr(11));
  size_t i = 0;
  while (i < s.size() && (std::isdigit((unsigned char)s[i]) || s[i] == ':' || s[i] == '.'))
    ++i;
  Time t;
  if (!parse_time(s.substr(0, i), t))
    return false;
  std::string_view z = trim_ws(s.substr(i));
  int32_t off = 0;
  if (z.empty()) {
    off = local_offset(query_start());
  } else if (z == "Z" || z == "z") {
    off = 0;
  } else {
    if (z[0] != '+' && z[0] != '-')
      return false;
    int sign = z[0] == '-' ? -1 : 1;
    z.remove_prefix(1);
    int parts[3] = {0, 0, 0};
    for (int k = 0; k < 3 && !z.empty(); ++k) {
      if (k > 0 && z[0] == ':')
        z.remove_prefix(1);
      if (z.size() < 2 || !std::isdigit((unsigned char)z[0]) || !std::isdigit((unsigned char)z[1]))
        return false;
      parts[k] = (z[0] - '0') * 10 + (z[1] - '0');
      z.remove_prefix(2);
    }
    if (!z.empty() || parts[0] > 15 || parts[1] > 59 || parts[2] > 59)
      return false;
    off = sign * (parts[0] * 3600 + parts[1] * 60 + parts[2]);
  }
  out = TimeTz(t.micros, off);
  return true;
}

Time make_time_f::operator()(int64_t h, int64_t mi, double s) const {
  if (h < 0 || h > 23 || mi < 0 || mi > 59 || !(s >= 0) || s > 60) {
    char buf[96];
    std::snprintf(buf, sizeof buf, "Conversion Error: Time out of range: %lld:%lld:%f", (long long)h,
                  (long long)mi, s);
    fail(buf);
  }
  int64_t whole = int64_t(s);
  int64_t us = int64_t(std::llround((s - double(whole)) * 1e6));
  return Time{((h * 60 + mi) * 60 + whole) * MICROS_PER_SEC + us};
}

bool parse_interval(std::string_view s, Interval& out) {
  s = trim_ws(s);
  if (s.empty())
    return false;
  int64_t months = 0, days = 0, us = 0;
  std::vector<std::string_view> toks;
  for (size_t i = 0; i < s.size();) {
    while (i < s.size() && std::isspace((unsigned char)s[i]))
      ++i;
    size_t j = i;
    while (j < s.size() && !std::isspace((unsigned char)s[j]))
      ++j;
    if (j > i)
      toks.push_back(s.substr(i, j - i));
    i = j;
  }
  for (size_t i = 0; i < toks.size();) {
    std::string_view t = toks[i];
    if (t.find(':') != std::string_view::npos) {
      bool neg = t[0] == '-';
      if (neg)
        t.remove_prefix(1);
      size_t c1 = t.find(':'), c2 = t.find(':', c1 + 1);
      int64_t h, m, sec = 0;
      if (!parse_digits(t.substr(0, c1), h) ||
          !parse_digits(t.substr(c1 + 1, c2 == t.npos ? t.npos : c2 - c1 - 1), m))
        return false;
      if (c2 != t.npos && !parse_seconds(t.substr(c2 + 1), sec, 6))
        return false;
      int64_t v = (h * 3600 + m * 60) * MICROS_PER_SEC + sec;
      us += neg ? -v : v;
      ++i;
      continue;
    }
    if (i + 1 >= toks.size())
      return false;
    double v;
    std::string_view num = t;
    if (!num.empty() && num[0] == '+')
      num.remove_prefix(1);
    auto r = std::from_chars(num.data(), num.data() + num.size(), v);
    if (r.ec != std::errc() || r.ptr != num.data() + num.size())
      return false;
    std::string unit;
    for (char c : toks[i + 1])
      unit.push_back((char)std::tolower((unsigned char)c));
    if (unit.size() > 1 && unit.back() == 's' && unit != "ms" && unit != "us")
      unit.pop_back();
    double whole = std::trunc(v), frac = v - whole;
    if (unit == "year" || unit == "y" || unit == "yr")
      months += std::llround(v * 12);
    else if (unit == "month" || unit == "mon") {
      months += int64_t(whole);
      days += std::llround(frac * 30);
    } else if (unit == "week" || unit == "w") {
      double d = v * 7;
      days += int64_t(std::trunc(d));
      us += std::llround((d - std::trunc(d)) * double(MICROS_PER_DAY));
    } else if (unit == "day" || unit == "d") {
      days += int64_t(whole);
      us += std::llround(frac * double(MICROS_PER_DAY));
    } else if (unit == "hour" || unit == "h" || unit == "hr")
      us += std::llround(v * 3.6e9);
    else if (unit == "minute" || unit == "min" || unit == "m")
      us += std::llround(v * 6e7);
    else if (unit == "second" || unit == "sec" || unit == "s")
      us += std::llround(v * 1e6);
    else if (unit == "millisecond" || unit == "msec" || unit == "ms")
      us += std::llround(v * 1e3);
    else if (unit == "microsecond" || unit == "usec" || unit == "us")
      us += std::llround(v);
    else if (unit == "decade")
      months += std::llround(v * 120);
    else if (unit == "century" || unit == "centurie")
      months += std::llround(v * 1200);
    else
      return false;
    i += 2;
  }
  out = Interval{int32_t(months), int32_t(days), us};
  return true;
}

bool parse_decimal(std::string_view s, int scale, __int128& out) {
  s = trim_ws(s);
  bool neg = false;
  if (!s.empty() && (s[0] == '-' || s[0] == '+')) {
    neg = s[0] == '-';
    s.remove_prefix(1);
  }
  size_t dot = s.find('.');
  std::string_view ip = s.substr(0, dot), fp = dot == s.npos ? "" : s.substr(dot + 1);
  if (ip.empty() && fp.empty())
    return false;
  __int128 v = 0;
  int fs = 0;
  for (char c : ip) {
    if (c < '0' || c > '9' || __builtin_mul_overflow(v, 10, &v))
      return false;
    v += c - '0';
  }
  for (char c : fp) {
    if (c < '0' || c > '9')
      return false;
    if (fs < 38 && !__builtin_mul_overflow(v, 10, &v)) {
      v += c - '0';
      ++fs;
    }
  }
  out = rescale(neg ? -v : v, fs, scale);
  return true;
}

void check_width(__int128 v, int w, const std::string& what) {
  __int128 lim = pow10_i128(w);
  if (v >= lim || v <= -lim)
    fail("Conversion Error: Could not cast value " + what + " to DECIMAL");
}

std::pair<int64_t, int64_t> iso_week(int64_t days) {
  int64_t wd = (weekday(days) + 6) % 7; // Monday = 0
  int64_t thursday = days - wd + 3;
  int64_t y = civil_from_days(thursday).y;
  int64_t first = days_from_civil(y, 1, 1);
  return {y, (thursday - first) / 7 + 1};
}

bool parse_int(std::string_view s, int64_t& out) {
  if (!s.empty() && s[0] == '+')
    s.remove_prefix(1);
  auto r = std::from_chars(s.data(), s.data() + s.size(), out);
  return r.ec == std::errc() && r.ptr == s.data() + s.size() && !s.empty();
}

bool parse_i128(std::string_view s, __int128& out) {
  bool neg = false;
  if (!s.empty() && (s[0] == '+' || s[0] == '-')) {
    neg = s[0] == '-';
    s.remove_prefix(1);
  }
  if (s.empty())
    return false;
  __int128 v = 0;
  for (char c : s) {
    if (c < '0' || c > '9' || __builtin_mul_overflow(v, 10, &v) ||
        __builtin_add_overflow(v, neg ? -(c - '0') : (c - '0'), &v))
      return false;
  }
  out = v;
  return true;
}

bool parse_float(std::string_view s, double& out) {
  if (!s.empty() && s[0] == '+')
    s.remove_prefix(1);
  auto r = std::from_chars(s.data(), s.data() + s.size(), out);
  return r.ec == std::errc() && r.ptr == s.data() + s.size() && !s.empty();
}

bool iequals(std::string_view a, std::string_view b) {
  if (a.size() != b.size())
    return false;
  for (size_t i = 0; i < a.size(); ++i)
    if (std::tolower((unsigned char)a[i]) != std::tolower((unsigned char)b[i]))
      return false;
  return true;
}

bool parse_bool(std::string_view s, bool& out) {
  if (iequals(s, "true")) {
    out = true;
    return true;
  }
  if (iequals(s, "false")) {
    out = false;
    return true;
  }
  return false;
}

bool like_match(std::string_view s, std::string_view p, bool ci) {
  auto eqc = [ci](char a, char b) {
    return ci ? std::tolower((unsigned char)a) == std::tolower((unsigned char)b)
              : a == b;
  };
  size_t si = 0, pi = 0, star = std::string_view::npos, mark = 0;
  while (si < s.size()) {
    if (pi < p.size() && (p[pi] == '_' || (p[pi] != '%' && eqc(p[pi], s[si])))) {
      ++si;
      ++pi;
    } else if (pi < p.size() && p[pi] == '%') {
      star = pi++;
      mark = si;
    } else if (star != std::string_view::npos) {
      pi = star + 1;
      si = ++mark;
    } else {
      return false;
    }
  }
  while (pi < p.size() && p[pi] == '%')
    ++pi;
  return pi == p.size();
}

Timestamp date_trunc_f::operator()(Timestamp t) const {
    int64_t days = ts_days(t), us = ts_time(t);
    Civil c = civil_from_days(days);
    auto day = [](int64_t y, int64_t m, int64_t d) {
      return Timestamp(days_from_civil(y, m, d) * MICROS_PER_DAY);
    };
    auto at = [&](int64_t unit) { return Timestamp(days * MICROS_PER_DAY + us / unit * unit); };
    switch (p) {
    case part::millennium: return day(floordiv(c.y, 1000) * 1000, 1, 1);
    case part::century: return day(floordiv(c.y, 100) * 100, 1, 1);
    case part::decade: return day(floordiv(c.y, 10) * 10, 1, 1);
    case part::year: return day(c.y, 1, 1);
    case part::quarter: return day(c.y, (c.m - 1) / 3 * 3 + 1, 1);
    case part::month: return day(c.y, c.m, 1);
    case part::week: return Timestamp((days - (weekday(days) + 6) % 7) * MICROS_PER_DAY);
    case part::isoyear: {
      int64_t y = iso_week(days).first;
      int64_t jan4 = days_from_civil(y, 1, 4);
      return Timestamp((jan4 - (weekday(jan4) + 6) % 7) * MICROS_PER_DAY);
    }
    case part::day: return Timestamp(days * MICROS_PER_DAY);
    case part::hour: return at(3600 * MICROS_PER_SEC);
    case part::minute: return at(60 * MICROS_PER_SEC);
    case part::second: return at(MICROS_PER_SEC);
    case part::millisecond: return at(1000);
    default: return t;
    }
  }

int64_t date_diff_f::operator()(Timestamp a, Timestamp b) const {
    Civil x = civil_from_days(ts_days(a)), y = civil_from_days(ts_days(b));
    auto by = [&](int64_t unit) { return floordiv(b.micros, unit) - floordiv(a.micros, unit); };
    switch (p) {
    case part::millennium: return y.y / 1000 - x.y / 1000;
    case part::century: return y.y / 100 - x.y / 100;
    case part::decade: return y.y / 10 - x.y / 10;
    case part::year: return y.y - x.y;
    case part::isoyear: return iso_week(ts_days(b)).first - iso_week(ts_days(a)).first;
    case part::quarter: return (y.y * 4 + (y.m - 1) / 3) - (x.y * 4 + (x.m - 1) / 3);
    case part::month: return (y.y * 12 + y.m) - (x.y * 12 + x.m);
    case part::week: return (ts_days(b) - ts_days(a)) / 7;
    case part::day:
    case part::dayofweek:
    case part::isodayofweek:
    case part::dayofyear: return ts_days(b) - ts_days(a);
    case part::hour: return by(3600 * MICROS_PER_SEC);
    case part::minute: return by(60 * MICROS_PER_SEC);
    case part::second:
    case part::epoch: return by(MICROS_PER_SEC);
    case part::millisecond: return by(1000);
    case part::microsecond: return b.micros - a.micros;
    }
    return 0;
  }

std::string strftime_f::operator()(Timestamp t, std::string_view f) const {
    int64_t days = ts_days(t), us = ts_time(t);
    Civil c = civil_from_days(days);
    int64_t h = us / (3600 * MICROS_PER_SEC), mi = us / (60 * MICROS_PER_SEC) % 60,
            s = us / MICROS_PER_SEC % 60, frac = us % MICROS_PER_SEC;
    std::string r;
    auto num = [&](int64_t v, int width, bool pad) {
      std::string x = std::to_string(v);
      if (pad && (int)x.size() < width)
        r.append(width - x.size(), '0');
      r += x;
    };
    for (size_t i = 0; i < f.size(); ++i) {
      if (f[i] != '%' || i + 1 == f.size()) {
        r.push_back(f[i]);
        continue;
      }
      char k = f[++i];
      bool pad = true;
      if (k == '-' && i + 1 < f.size()) {
        pad = false;
        k = f[++i];
      }
      switch (k) {
      case 'Y': num(c.y, 4, pad); break;
      case 'y': num(c.y % 100, 2, pad); break;
      case 'm': num(c.m, 2, pad); break;
      case 'd': num(c.d, 2, pad); break;
      case 'H': num(h, 2, pad); break;
      case 'I': num(h % 12 == 0 ? 12 : h % 12, 2, pad); break;
      case 'M': num(mi, 2, pad); break;
      case 'S': num(s, 2, pad); break;
      case 'f': num(frac, 6, true); break;
      case 'g': num(frac / 1000, 3, true); break;
      case 'n': num(frac * 1000, 9, true); break;
      case 'p': r += h < 12 ? "AM" : "PM"; break;
      case 'j': num(days - days_from_civil(c.y, 1, 1) + 1, 3, pad); break;
      case 'a': r.append(DAYS[weekday(days)], 3); break;
      case 'A': r += DAYS[weekday(days)]; break;
      case 'b':
      case 'h': r.append(MONTHS[c.m - 1], 3); break;
      case 'B': r += MONTHS[c.m - 1]; break;
      case 'w': num(weekday(days), 1, pad); break;
      case 'u': num(weekday(days) == 0 ? 7 : weekday(days), 1, pad); break;
      case 'V': num(iso_week(days).second, 2, pad); break;
      case 'G': num(iso_week(days).first, 4, pad); break;
      case 'F': num(c.y, 4, true); r += '-'; num(c.m, 2, true); r += '-'; num(c.d, 2, true); break;
      case 'T': num(h, 2, true); r += ':'; num(mi, 2, true); r += ':'; num(s, 2, true); break;
      case 'x': r += to_text(Date{int32_t(days)}); break;
      case 'X': num(h, 2, true); r += ':'; num(mi, 2, true); r += ':'; num(s, 2, true); break;
      case 'c': r += to_text(Timestamp(t.micros - frac)); break;
      case 'z': r += "+00"; break;
      case 'Z': break;
      case '%': r.push_back('%'); break;
      default:
        fail(std::string("Invalid Input Error: unsupported strftime format %") + k);
      }
    }
    return r;
  }

Timestamp make_ts_f::operator()(int64_t y, int64_t m, int64_t d, int64_t h, int64_t mi, double s) const {
  Date day = make_date_checked(y, m, d);
  if (h < 0 || h > 23 || mi < 0 || mi > 59 || !(s >= 0) || s > 60) {
    char buf[96];
    std::snprintf(buf, sizeof buf, "Conversion Error: Time out of range: %lld:%lld:%f", (long long)h,
                  (long long)mi, s);
    fail(buf);
  }
  int64_t whole = int64_t(s);
  int64_t us = int64_t(std::llround((s - double(whole)) * 1e6));
  return Timestamp(day) + Interval{0, 0, ((h * 60 + mi) * 60 + whole) * MICROS_PER_SEC + us};
}

Interval age_f::operator()(Timestamp a, Timestamp b) const {
  static const int64_t mdays[2][13] = {{0, 31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31},
                                       {0, 31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31}};
  Civil c1 = civil_from_days(ts_days(a)), c2 = civil_from_days(ts_days(b));
  int64_t t1 = ts_time(a), t2 = ts_time(b);
  int64_t y = c1.y - c2.y, mo = c1.m - c2.m, d = c1.d - c2.d;
  int64_t h = t1 / 3600000000 - t2 / 3600000000;
  int64_t mi = t1 / 60000000 % 60 - t2 / 60000000 % 60;
  int64_t s = t1 / MICROS_PER_SEC % 60 - t2 / MICROS_PER_SEC % 60;
  int64_t us = t1 % MICROS_PER_SEC - t2 % MICROS_PER_SEC;
  const bool flip = a < b;
  if (flip) {
    y = -y; mo = -mo; d = -d; h = -h; mi = -mi; s = -s; us = -us;
  }
  while (us < 0) { us += MICROS_PER_SEC; --s; }
  while (s < 0) { s += 60; --mi; }
  while (mi < 0) { mi += 60; --h; }
  while (h < 0) { h += 24; --d; }
  while (d < 0) {
    const Civil& c = flip ? c1 : c2;
    d += mdays[is_leap(c.y)][c.m];
    --mo;
  }
  while (mo < 0) { mo += 12; --y; }
  if (flip) {
    y = -y; mo = -mo; d = -d; h = -h; mi = -mi; s = -s; us = -us;
  }
  return Interval{int32_t(y * 12 + mo), int32_t(d), ((h * 60 + mi) * 60 + s) * MICROS_PER_SEC + us};
}

int64_t date_sub_months_f::operator()(int64_t div, Timestamp a, Timestamp b) const {
  if (a > b)
    return -(*this)(div, b, a);
  // When b is on the last day of its month, a later day-of-month in a
  // counts as reached (Jan 31 .. Feb 29 is one month).
  Civil ce = civil_from_days(ts_days(b));
  int64_t end_days = days_in_month(ce.y, ce.m);
  if (ce.d == end_days) {
    Civil cs = civil_from_days(ts_days(a));
    if (cs.d > end_days || (cs.d == end_days && ts_time(a) < ts_time(b)))
      a = Timestamp(days_from_civil(cs.y, cs.m, std::min(end_days, days_in_month(cs.y, cs.m))) * MICROS_PER_DAY + ts_time(a));
  }
  return age_f{}(b, a).months / div;
}

namespace {
constexpr int64_t BUCKET_ORIGIN_MICROS = 946857600000000LL; // 2000-01-03 (a Monday)
constexpr int64_t BUCKET_ORIGIN_MONTHS = 360;               // 2000-01
int64_t epoch_months(Timestamp t) {
  Civil c = civil_from_days(ts_days(t));
  return (c.y - 1970) * 12 + c.m - 1;
}
int64_t floor_to(int64_t x, int64_t w) { return floordiv(x, w) * w; }
void bucket_check(const Interval& w) {
  if (w.months && (w.days || w.micros))
    fail("Not implemented Error: Month intervals cannot have day or time component");
  if (w.months < 0 || w.days < 0 || w.micros < 0 || (!w.months && !w.days && !w.micros) ||
      (!w.months && int64_t(w.days) * MICROS_PER_DAY + w.micros <= 0))
    fail("Out of Range Error: Period must be greater than 0");
}
Timestamp bucket(const Interval& w, Timestamp t, int64_t origin_us, int64_t origin_months) {
  bucket_check(w);
  if (w.months) {
    int64_t m = floor_to(epoch_months(t) - origin_months, w.months) + origin_months;
    int64_t y = floordiv(m, 12);
    return Timestamp(Date{int32_t(days_from_civil(1970 + y, m - y * 12 + 1, 1))});
  }
  int64_t width = int64_t(w.days) * MICROS_PER_DAY + w.micros;
  int64_t o = origin_us % width;
  int64_t x;
  if (__builtin_sub_overflow(t.micros, o, &x))
    fail("Out of Range Error: timestamp out of range");
  return Timestamp(floor_to(x, width) + o);
}
} // namespace

Timestamp time_bucket_f::operator()(const Interval& w, Timestamp t) const {
  return bucket(w, t, BUCKET_ORIGIN_MICROS, BUCKET_ORIGIN_MONTHS);
}
Timestamp time_bucket_f::operator()(const Interval& w, Timestamp t, const Interval& off) const {
  return bucket(w, t - off, BUCKET_ORIGIN_MICROS, BUCKET_ORIGIN_MONTHS) + off;
}
Timestamp time_bucket_f::operator()(const Interval& w, Timestamp t, Timestamp origin) const {
  return bucket(w, t, origin.micros, epoch_months(origin));
}

bool strptime_parse(std::string_view s, std::string_view f, Timestamp& out, StrpZone* zone) {
  int64_t y = 1900, mo = 1, d = 1, h = 0, mi = 0, sec = 0, us = 0, yday = -1;
  int pm = -1; // -1: no %p, 0: AM, 1: PM
  bool hour12 = false;
  size_t p = 0;
  auto space = [](char c) { return c == ' ' || c == '\t' || c == '\n' || c == '\r'; };
  // Up to `width` digits (after optional spaces), at least one.
  auto number = [&](int width, int64_t& v, int* ndigits = nullptr) {
    while (p < s.size() && space(s[p]))
      ++p;
    size_t start = p;
    v = 0;
    while (p < s.size() && p - start < size_t(width) && s[p] >= '0' && s[p] <= '9')
      v = v * 10 + (s[p++] - '0');
    if (ndigits)
      *ndigits = int(p - start);
    return p > start;
  };
  auto ieq = [](std::string_view a, std::string_view b) {
    if (a.size() != b.size())
      return false;
    for (size_t i = 0; i < a.size(); ++i)
      if (std::tolower((unsigned char)a[i]) != std::tolower((unsigned char)b[i]))
        return false;
    return true;
  };
  // A full or abbreviated name from `names`; returns its index.
  auto name = [&](const char* const* names, int n, int64_t& idx) {
    for (int full = 1; full >= 0; --full)
      for (int i = 0; i < n; ++i) {
        std::string_view nm = names[i];
        if (!full)
          nm = nm.substr(0, 3);
        if (s.size() - p >= nm.size() && ieq(s.substr(p, nm.size()), nm)) {
          p += nm.size();
          idx = i;
          return true;
        }
      }
    return false;
  };
  for (size_t i = 0; i < f.size(); ++i) {
    if (f[i] != '%' || i + 1 == f.size()) {
      if (p >= s.size() || s[p] != f[i])
        return false;
      ++p;
      continue;
    }
    char k = f[++i];
    if (k == '-' && i + 1 < f.size())
      k = f[++i];
    int64_t v;
    int nd;
    switch (k) {
    case 'Y': if (!number(9, y)) return false; break;
    case 'y':
      if (!number(2, v)) return false;
      y = v < 69 ? 2000 + v : 1900 + v;
      break;
    case 'm': if (!number(2, mo) || mo < 1 || mo > 12) return false; break;
    case 'd':
    case 'e': if (!number(2, d) || d < 1 || d > 31) return false; break;
    case 'j': if (!number(3, yday) || yday < 1 || yday > 366) return false; break;
    case 'H': if (!number(2, h) || h > 23) return false; hour12 = false; break;
    case 'I': if (!number(2, h) || h < 1 || h > 12) return false; hour12 = true; break;
    case 'M': if (!number(2, mi) || mi > 59) return false; break;
    case 'S': if (!number(2, sec) || sec > 59) return false; break;
    case 'f':
    case 'g':
    case 'n': {
      int width = k == 'g' ? 3 : k == 'f' ? 6 : 9;
      if (!number(width, v, &nd)) return false;
      for (int z = nd; z < width; ++z) v *= 10;
      us = k == 'g' ? v * 1000 : k == 'f' ? v : v / 1000;
      break;
    }
    case 'p':
      if (s.size() - p >= 2 && ieq(s.substr(p, 2), "AM")) pm = 0;
      else if (s.size() - p >= 2 && ieq(s.substr(p, 2), "PM")) pm = 1;
      else return false;
      p += 2;
      break;
    case 'b':
    case 'h':
    case 'B':
      if (!name(MONTHS, 12, v)) return false;
      mo = v + 1;
      break;
    case 'a':
    case 'A':
      if (!name(DAYS, 7, v)) return false;
      break;
    case 'w': if (!number(1, v) || v > 6) return false; break;
    case 'u': if (!number(1, v) || v < 1 || v > 7) return false; break;
    case '%':
      if (p >= s.size() || s[p] != '%') return false;
      ++p;
      break;
    case 'z': {
      if (!zone)
        fail("Invalid Input Error: %z needs TIMESTAMP WITH TIME ZONE");
      while (p < s.size() && space(s[p]))
        ++p;
      if (p >= s.size() || (s[p] != '+' && s[p] != '-'))
        return false;
      int64_t sign = s[p++] == '-' ? -1 : 1, oh, om = 0;
      size_t st = p;
      if (!number(2, oh) || p - st != 2 || oh > 23)
        return false;
      if (p < s.size() && s[p] == ':')
        ++p;
      if (p < s.size() && s[p] >= '0' && s[p] <= '9') {
        st = p;
        if (!number(2, om) || p - st != 2 || om > 59)
          return false;
      }
      zone->has_off = true;
      zone->off = sign * (oh * 3600 + om * 60);
      break;
    }
    case 'Z': {
      if (!zone)
        fail("Invalid Input Error: %Z needs TIMESTAMP WITH TIME ZONE");
      size_t st = p;
      while (p < s.size() && !space(s[p]))
        ++p;
      if (p == st)
        return false;
      zone->name = std::string(s.substr(st, p - st));
      break;
    }
    default:
      fail(std::string("Invalid Input Error: unsupported strptime format %") + k);
    }
  }
  while (p < s.size() && space(s[p]))
    ++p;
  if (p != s.size())
    return false;
  if (pm >= 0 || hour12) {
    if (h == 12) h = 0;
    if (pm == 1) h += 12;
  }
  Date day = yday > 0 ? Date{int32_t(days_from_civil(y, 1, 1) + yday - 1)} : make_date_checked(y, mo, d);
  out = Timestamp(int64_t(day.days) * MICROS_PER_DAY + ((h * 60 + mi) * 60 + sec) * MICROS_PER_SEC + us);
  return true;
}

Date today_f::operator()() const { return Date{int32_t(ts_days(to_local(query_start())))}; }

bool strptime_tz(std::string_view s, std::string_view f, TimestampTz& out) {
  StrpZone z;
  Timestamp t;
  if (!strptime_parse(s, f, t, &z))
    return false;
  if (z.has_off) {
    out = TimestampTz(t.micros - z.off * MICROS_PER_SEC);
  } else if (!z.name.empty()) {
    const Zone* zone = find_zone(z.name);
    if (!zone)
      return false;
    out = TimestampTz(zone_utc(*zone, t.micros));
  } else {
    out = from_local(t);
  }
  return true;
}

std::string replace_f::operator()(std::string_view s, std::string_view from, std::string_view to) const {
    if (from.empty())
      return std::string(s);
    std::string r;
    size_t pos = 0, hit;
    while ((hit = s.find(from, pos)) != std::string_view::npos) {
      r.append(s.substr(pos, hit - pos));
      r.append(to);
      pos = hit + from.size();
    }
    r.append(s.substr(pos));
    return r;
  }

// ------------------------------------------------------------ nested types

void nested_str(std::string& o, std::string_view s, bool always) {
  bool quote = always || s.empty() || std::isspace(static_cast<unsigned char>(s.front())) ||
               std::isspace(static_cast<unsigned char>(s.back())) || iequals(s, "NULL") ||
               s.find_first_of(",:=[]{}()'\"\\") != std::string_view::npos;
  if (!quote) {
    o += s;
    return;
  }
  o += '\'';
  for (char c : s) {
    if (c == '\'' || c == '\\')
      o += '\\';
    o += c;
  }
  o += '\'';
}

// ------------------------------------------------------------ file lists

namespace {
bool is_url(std::string_view s) {
  size_t i = s.find("://");
  if (i == std::string_view::npos || i < 2)
    return false;
  for (char c : s.substr(0, i))
    if (!std::isalnum(static_cast<unsigned char>(c)) && c != '+')
      return false;
  return true;
}

std::string env_or(const char* k, const char* k2 = nullptr) {
  for (const char* n : {k, k2})
    if (n)
      if (const char* v = std::getenv(n); v && *v)
        return v;
  return "";
}

std::string curl_quote(const std::string& s) {
  std::string o = "\"";
  for (char c : s) {
    if (c == '"' || c == '\\')
      o += '\\';
    o += c;
  }
  return o + "\"";
}

// The URL curl fetches and a curl config with credentials (see
// source.rs remote_request, which this mirrors).
std::pair<std::string, std::string> remote_request(const std::string& url) {
  size_t i = url.find("://");
  std::string scheme = url.substr(0, i), rest = url.substr(i + 3);
  for (char& c : scheme)
    c = char(std::tolower(static_cast<unsigned char>(c)));
  if (scheme == "http" || scheme == "https")
    return {url, ""};
  if (scheme == "gs" || scheme == "gcs")
    return {"https://storage.googleapis.com/" + rest, ""};
  if (scheme == "s3" || scheme == "s3a" || scheme == "s3n") {
    size_t sl = rest.find('/');
    if (sl == std::string::npos)
      fail(url + ": expected s3://bucket/key");
    std::string bucket = rest.substr(0, sl), key = rest.substr(sl + 1);
    std::string region = env_or("AWS_REGION", "AWS_DEFAULT_REGION");
    if (region.empty())
      region = "us-east-1";
    std::string ep = env_or("AWS_ENDPOINT_URL_S3", "AWS_ENDPOINT_URL"), https;
    if (!ep.empty()) {
      while (!ep.empty() && ep.back() == '/')
        ep.pop_back();
      https = ep + "/" + bucket + "/" + key;
    } else {
      https = "https://" + bucket + ".s3." + region + ".amazonaws.com/" + key;
    }
    std::string cfg, id = env_or("AWS_ACCESS_KEY_ID"), secret = env_or("AWS_SECRET_ACCESS_KEY");
    if (!id.empty() && !secret.empty()) {
      cfg += "aws-sigv4 = " + curl_quote("aws:amz:" + region + ":s3") + "\n";
      cfg += "user = " + curl_quote(id + ":" + secret) + "\n";
      if (std::string t = env_or("AWS_SESSION_TOKEN"); !t.empty())
        cfg += "header = " + curl_quote("x-amz-security-token: " + t) + "\n";
    }
    return {https, cfg};
  }
  fail("unsupported URL scheme in " + url + " (http, https, s3 and gs work)");
}

} // namespace

int anon_file(const char* name) {
#ifdef __linux__
  int fd = ::memfd_create(name, 0);
  if (fd >= 0)
    return fd;
#endif
  std::string t = (env_or("TMPDIR").empty() ? std::string("/tmp") : env_or("TMPDIR")) + "/castql-XXXXXX";
  int fd2 = ::mkstemp(t.data());
  if (fd2 >= 0)
    ::unlink(t.c_str());
  return fd2;
}

std::string fd_path(int fd) {
#ifdef __linux__
  return "/proc/self/fd/" + std::to_string(fd);
#else
  return "/dev/fd/" + std::to_string(fd);
#endif
}

namespace {
// Fetches `https` (curl config `cfg`) into an anonymous file; its path
// (/proc/self/fd/N or /dev/fd/N) stays valid for the whole run.
std::string curl_fetch(const std::string& url, const std::string& https, const std::string& cfg) {
  int out = anon_file("castql-remote");
  int conf = anon_file("castql-curl");
  if (out < 0 || conf < 0)
    fail("cannot create a temporary file to download " + url);
  if (::write(conf, cfg.data(), cfg.size()) != ssize_t(cfg.size()))
    fail("cannot write a temporary file to download " + url);
#ifdef __linux__
  const std::string fdir = "/proc/self/fd/";
#else
  const std::string fdir = "/dev/fd/";
#endif
  std::string conf_path = fdir + std::to_string(conf);
  std::vector<std::string> args = {"curl", "-sSfL", "--retry", "2", "-K", conf_path, "--", https};
  std::vector<char*> argv;
  for (auto& a : args)
    argv.push_back(a.data());
  argv.push_back(nullptr);
  posix_spawn_file_actions_t fa;
  posix_spawn_file_actions_init(&fa);
  posix_spawn_file_actions_adddup2(&fa, out, 1);
  pid_t pid;
  int err = ::posix_spawnp(&pid, "curl", &fa, nullptr, argv.data(), environ);
  posix_spawn_file_actions_destroy(&fa);
  if (err != 0)
    fail("IO Error: reading " + url + " needs the curl program (" + std::strerror(err) + ")");
  int st = 0;
  while (::waitpid(pid, &st, 0) < 0 && errno == EINTR) {
  }
  ::close(conf);
  if (!WIFEXITED(st) || WEXITSTATUS(st) != 0) {
    int code = WIFEXITED(st) ? WEXITSTATUS(st) : -1;
    fail("IO Error: cannot read " + url + (code == 127 ? " (the curl program is missing)" : " (curl exit status " + std::to_string(code) + ")"));
  }
  return fdir + std::to_string(out);
}

std::string download(const std::string& url) {
  auto [https, cfg] = remote_request(url);
  return curl_fetch(url, https, cfg);
}

std::string read_all(const std::string& path) {
  std::string s;
  int fd = ::open(path.c_str(), O_RDONLY);
  if (fd < 0)
    return s;
  char buf[1 << 16];
  ssize_t n;
  while ((n = ::pread(fd, buf, sizeof buf, off_t(s.size()))) > 0)
    s.append(buf, size_t(n));
  ::close(fd);
  return s;
}

std::vector<std::string> xml_values(std::string_view xml, std::string_view tag) {
  std::string open = "<" + std::string(tag) + ">", close = "</" + std::string(tag) + ">";
  std::vector<std::string> out;
  size_t i = 0;
  while ((i = xml.find(open, i)) != std::string_view::npos) {
    size_t b = i + open.size(), e = xml.find(close, b);
    if (e == std::string_view::npos)
      break;
    std::string v(xml.substr(b, e - b));
    for (auto [from, to] : {std::pair{"&lt;", "<"}, {"&gt;", ">"}, {"&quot;", "\""}, {"&apos;", "'"}, {"&amp;", "&"}}) {
      for (size_t p = 0; (p = v.find(from, p)) != std::string::npos; p += std::strlen(to))
        v.replace(p, std::strlen(from), to);
    }
    out.push_back(std::move(v));
    i = e + close.size();
  }
  return out;
}

std::string url_encode(std::string_view s) {
  static const char* hex = "0123456789ABCDEF";
  std::string o;
  for (unsigned char c : s) {
    if (std::isalnum(c) || c == '-' || c == '_' || c == '.' || c == '~') {
      o += char(c);
    } else {
      o += '%';
      o += hex[c >> 4];
      o += hex[c & 15];
    }
  }
  return o;
}

std::string url_decode(std::string_view s) {
  std::string o;
  auto h = [](char c) { return c >= '0' && c <= '9' ? c - '0' : (c | 32) >= 'a' && (c | 32) <= 'f' ? (c | 32) - 'a' + 10 : -1; };
  for (size_t i = 0; i < s.size(); ++i) {
    if (s[i] == '%' && i + 2 < s.size() && h(s[i + 1]) >= 0 && h(s[i + 2]) >= 0) {
      o += char(h(s[i + 1]) * 16 + h(s[i + 2]));
      i += 2;
    } else {
      o += s[i] == '+' ? ' ' : s[i];
    }
  }
  return o;
}
} // namespace

std::optional<std::string> hive_raw(std::string_view path, std::string_view key) {
  auto q = path.find_first_of("?#");
  if (is_url(path) && q != std::string_view::npos)
    path = path.substr(0, q);
  auto slash = path.rfind('/');
  if (slash == std::string_view::npos)
    return std::nullopt;
  std::string_view dirs = path.substr(0, slash);
  auto decode = [](std::string_view s) {
    std::string out;
    for (size_t i = 0; i < s.size(); ++i) {
      auto hex = [](char c) { return c >= '0' && c <= '9' ? c - '0' : (c | 32) >= 'a' && (c | 32) <= 'f' ? (c | 32) - 'a' + 10 : -1; };
      if (s[i] == '%' && i + 2 < s.size() && hex(s[i + 1]) >= 0 && hex(s[i + 2]) >= 0) {
        out += char(hex(s[i + 1]) * 16 + hex(s[i + 2]));
        i += 2;
      } else {
        out += s[i];
      }
    }
    return out;
  };
  std::optional<std::string> found;
  size_t start = 0;
  while (start <= dirs.size()) {
    size_t end = dirs.find('/', start);
    if (end == std::string_view::npos)
      end = dirs.size();
    std::string_view seg = dirs.substr(start, end - start);
    auto eq = seg.find('=');
    if (eq != std::string_view::npos && eq > 0 && decode(seg.substr(0, eq)) == key) {
      std::string_view v = seg.substr(eq + 1);
      found = v == "__HIVE_DEFAULT_PARTITION__" ? std::nullopt : std::optional<std::string>(decode(v));
    }
    start = end + 1;
  }
  return found;
}

std::string_view compression_of(std::string_view p) {
  auto q = p.find_first_of("?#");
  if (is_url(p) && q != std::string_view::npos)
    p = p.substr(0, q);
  auto ends = [&](std::string_view s) {
    return p.size() >= s.size() && iequals(p.substr(p.size() - s.size()), s);
  };
  if (ends(".gz") || ends(".gzip"))
    return "gzip";
  if (ends(".zst") || ends(".zstd"))
    return "zstd";
  return "";
}

const std::string& local_file(const std::string& f, const char* compression) {
  static std::mutex mu;
  static std::map<std::string, std::string> files;
  std::lock_guard<std::mutex> lock(mu);
  const std::string key = f + '\n' + compression;
  auto it = files.find(key);
  if (it == files.end()) {
    std::string p = is_url(f) ? download(f) : f;
    std::string kind = compression;
    if (kind == "auto")
      kind = std::string(compression_of(f));
    else if (kind == "none" || kind == "uncompressed")
      kind.clear();
    if (!kind.empty())
      p = decompress_file(p, kind);
    it = files.emplace(key, p).first;
  }
  return it->second;
}


namespace {
// fnmatch-style matching of one path segment: * ? [abc] [!a-z] \x.
bool seg_match(std::string_view p, std::string_view s) {
  size_t pi = 0, si = 0, star = std::string_view::npos, mark = 0;
  // A class at p[i] ('['): 1 matched, 0 not, -1 not a class; i moves past it.
  auto cls = [&](size_t& i, char c) -> int {
    size_t j = i + 1;
    bool neg = j < p.size() && (p[j] == '!' || p[j] == '^');
    if (neg)
      ++j;
    bool hit = false, first = true;
    while (j < p.size() && (first || p[j] != ']')) {
      if (j + 2 < p.size() && p[j + 1] == '-' && p[j + 2] != ']') {
        hit |= c >= p[j] && c <= p[j + 2];
        j += 3;
      } else {
        hit |= c == p[j];
        ++j;
      }
      first = false;
    }
    if (j >= p.size())
      return -1;
    i = j + 1;
    return hit != neg;
  };
  while (si < s.size()) {
    if (pi < p.size()) {
      char c = p[pi];
      if (c == '*') {
        star = pi++;
        mark = si;
        continue;
      }
      if (c == '?') {
        ++pi, ++si;
        continue;
      }
      if (c == '[') {
        size_t i = pi;
        int r = cls(i, s[si]);
        if (r == 1) {
          pi = i, ++si;
          continue;
        }
        if (r == -1 && s[si] == '[') {
          ++pi, ++si;
          continue;
        }
      } else {
        size_t w = 1;
        if (c == '\\' && pi + 1 < p.size())
          c = p[pi + 1], w = 2;
        if (c == s[si]) {
          pi += w, ++si;
          continue;
        }
      }
    }
    if (star == std::string_view::npos)
      return false;
    pi = star + 1;
    si = ++mark;
  }
  while (pi < p.size() && p[pi] == '*')
    ++pi;
  return pi == p.size();
}

bool has_magic(std::string_view s) { return s.find_first_of("*?[") != std::string_view::npos; }

std::vector<std::string> list_dir(const std::string& dir) {
  std::vector<std::string> names;
  DIR* d = ::opendir(dir.empty() ? "." : dir.c_str());
  if (!d)
    return names;
  while (dirent* e = ::readdir(d)) {
    std::string_view n = e->d_name;
    if (n != "." && n != "..")
      names.emplace_back(n);
  }
  ::closedir(d);
  std::sort(names.begin(), names.end());
  return names;
}

bool path_is(const std::string& p, bool dir) {
  struct stat st;
  if (::stat(p.empty() ? "." : p.c_str(), &st) != 0)
    return false;
  return dir ? S_ISDIR(st.st_mode) : S_ISREG(st.st_mode);
}

std::string path_join(const std::string& base, const std::string& n) {
  if (base.empty())
    return n;
  return base.back() == '/' ? base + n : base + "/" + n;
}

// Expands segs[i..] under directory `base`.
void glob_from(const std::string& base, const std::vector<std::string>& segs, size_t i,
               std::vector<std::string>& out) {
  if (i == segs.size()) {
    if (path_is(base, false))
      out.push_back(base);
    return;
  }
  const std::string& sg = segs[i];
  const bool last = i + 1 == segs.size();
  if (sg == "**") {
    glob_from(base, segs, i + 1, out);
    for (const auto& n : list_dir(base)) {
      std::string p = path_join(base, n);
      if (n[0] != '.' && path_is(p, true))
        glob_from(p, segs, i, out);
    }
    return;
  }
  if (!has_magic(sg)) {
    std::string p = path_join(base, sg);
    if (path_is(p, !last))
      glob_from(p, segs, i + 1, out);
    return;
  }
  for (const auto& n : list_dir(base)) {
    if ((n[0] == '.' && sg[0] != '.') || !seg_match(sg, n))
      continue;
    std::string p = path_join(base, n);
    if (path_is(p, !last))
      glob_from(p, segs, i + 1, out);
  }
}
} // namespace

namespace {
// Whether `path` matches the glob `pattern` segment by segment (`**`: any
// number of segments).
bool path_match(const std::vector<std::string_view>& p, size_t i, const std::vector<std::string_view>& s, size_t j) {
  if (i == p.size())
    return j == s.size();
  if (p[i] == "**") {
    for (size_t k = j; k <= s.size(); ++k)
      if (path_match(p, i + 1, s, k))
        return true;
    return false;
  }
  return j < s.size() && seg_match(p[i], s[j]) && path_match(p, i + 1, s, j + 1);
}
std::vector<std::string_view> split_path(std::string_view s) {
  std::vector<std::string_view> out;
  size_t i = 0;
  for (;;) {
    size_t j = s.find('/', i);
    out.push_back(s.substr(i, j == std::string_view::npos ? std::string_view::npos : j - i));
    if (j == std::string_view::npos)
      return out;
    i = j + 1;
  }
}

// The objects of an s3:// glob, listed with ListObjectsV2 (as source.rs
// remote_glob).
std::vector<std::string> remote_glob(std::string_view pattern) {
  std::string pat(pattern);
  size_t sep = pat.find("://");
  std::string scheme = pat.substr(0, sep), rest = pat.substr(sep + 3);
  for (char& c : scheme)
    c = char(std::tolower(uint8_t(c)));
  if (scheme != "s3" && scheme != "s3a" && scheme != "s3n")
    fail("glob patterns over remote files work for s3:// only: " + pat);
  size_t slash = rest.find('/');
  if (slash == std::string::npos)
    fail(pat + ": expected s3://bucket/key");
  std::string bucket = rest.substr(0, slash), key = rest.substr(slash + 1);
  std::string prefix = key.substr(0, key.find_first_of("*?["));
  auto [root, cfg] = remote_request(scheme + "://" + bucket + "/");
  while (!root.empty() && root.back() == '/')
    root.pop_back();
  auto kp = split_path(key);
  std::vector<std::string> out;
  std::string token;
  for (;;) {
    std::string url = root + "?list-type=2&encoding-type=url&prefix=" + url_encode(prefix);
    if (!token.empty())
      url += "&continuation-token=" + url_encode(token);
    std::string path = curl_fetch(pat, url, cfg);
    std::string xml = read_all(path);
    int fd = std::atoi(path.substr(path.rfind('/') + 1).c_str());
    ::close(fd);
    for (const std::string& k : xml_values(xml, "Key")) {
      std::string name = url_decode(k);
      if (path_match(kp, 0, split_path(name), 0))
        out.push_back(scheme + "://" + bucket + "/" + name);
    }
    auto trunc = xml_values(xml, "IsTruncated");
    auto next = xml_values(xml, "NextContinuationToken");
    if (trunc.empty() || trunc[0] != "true" || next.empty())
      break;
    token = next[0];
  }
  std::sort(out.begin(), out.end());
  out.erase(std::unique(out.begin(), out.end()), out.end());
  return out;
}
} // namespace

std::vector<std::string> expand_glob(std::string_view pattern) {
  if (is_url(pattern)) {
    size_t sep = pattern.find("://");
    if (sep != std::string_view::npos && has_magic(pattern.substr(sep + 3)))
      return remote_glob(pattern);
    return {std::string(pattern)};
  }
  if (!has_magic(pattern))
    return {std::string(pattern)};
  std::vector<std::string> segs;
  for (size_t i = 0; i <= pattern.size();) {
    size_t j = pattern.find('/', i);
    if (j == std::string_view::npos)
      j = pattern.size();
    if (j > i)
      segs.emplace_back(pattern.substr(i, j - i));
    i = j + 1;
  }
  // The leading segments without wildcards are the base directory.
  std::string base = pattern[0] == '/' ? "/" : "";
  size_t k = 0;
  for (; k + 1 < segs.size() && !has_magic(segs[k]); ++k)
    base = path_join(base, segs[k]);
  std::vector<std::string> out;
  glob_from(base, segs, k, out);
  std::sort(out.begin(), out.end());
  out.erase(std::unique(out.begin(), out.end()), out.end());
  return out;
}

std::vector<std::string> source_files(std::initializer_list<const char*> patterns) {
  std::vector<std::string> out;
  for (const char* p : patterns) {
    auto f = expand_glob(p);
    if (f.empty())
      fail(std::string("IO Error: No files found that match the pattern \"") + p + "\"");
    out.insert(out.end(), f.begin(), f.end());
  }
  return out;
}

CsvReader::CsvReader(const char* path, CsvOpts opts) : path_(path), opts_(std::move(opts)) {
    int fd = ::open(path, O_RDONLY);
    if (fd < 0)
      fail(std::string("cannot open ") + path);
    struct stat st;
    if (::fstat(fd, &st) == 0 && S_ISREG(st.st_mode) && st.st_size > 0) {
      // Private and writable: quoted fields are unescaped in place, which
      // copies only the pages touched. Not prefaulted (MAP_POPULATE): faults
      // as the parser advances are cheaper, and can be taken in parallel.
      void* m = ::mmap(nullptr, size_t(st.st_size), PROT_READ | PROT_WRITE, MAP_PRIVATE, fd, 0);
      if (m != MAP_FAILED) {
        ::madvise(m, size_t(st.st_size), MADV_SEQUENTIAL);
        data_ = static_cast<char*>(m);
        size_ = size_t(st.st_size);
        mapped_ = true;
      }
    }
    if (!mapped_) {
      char buf[1 << 16];
      ssize_t n;
      while ((n = ::read(fd, buf, sizeof buf)) > 0)
        owned_.append(buf, size_t(n));
      data_ = owned_.data();
      size_ = owned_.size();
    }
    ::close(fd);
    for (size_t i = 0; i < opts_.skip && pos_ < size_; ++i) {
      if (opts_.comment && data_[pos_] == opts_.comment)
        --i; // comment lines do not count
      const void* nl = std::memchr(data_ + pos_, '\n', size_ - pos_);
      pos_ = nl ? size_t(static_cast<const char*>(nl) - data_) + 1 : size_;
      ++line_;
    }
    if (opts_.header) {
      if (!next())
        fail(std::string(path) + ": missing header line");
      header_ = fields_;
    }
    want_ = 0;
  }

bool CsvReader::has_column(std::string_view name) const {
  for (std::string_view h : header_) {
    if (h.find(":<") != std::string_view::npos)
      h = h.substr(0, h.find(':'));
    if (iequals(h, name))
      return true;
  }
  return false;
}

CsvReader::CsvReader(CsvReader& base, size_t part)
    : path_(base.path_), opts_(base.opts_), base_(&base), part_(part), data_(base.data_), size_(base.size_),
      want_(base.want_), header_(base.header_) {
  start_ = pos_ = base.starts_[part];
  end_ = part + 1 < base.starts_.size() ? base.starts_[part + 1] : size_;
  fields_.reserve(base.fields_.capacity());
  if (part > 0)
    spec_ = std::make_unique<Speculative>(true);
}

size_t CsvReader::estimate_rows() const {
  const size_t e = std::min(end_, size_);
  if (pos_ >= e)
    return 0;
  const size_t bytes = e - pos_, sample = std::min<size_t>(bytes, 1 << 16);
  size_t lines = size_t(std::count(data_ + pos_, data_ + pos_ + sample, '\n'));
  return lines ? bytes / (sample / lines) + 16 : 16;
}

CsvReader::~CsvReader() {
  // A part publishes where its records ended (for check_split).
  if (base_)
    base_->ends_[part_] = pos_ < start_ ? start_ : pos_;
  if (mapped_)
    ::munmap(data_, size_);
}

size_t CsvReader::split(size_t n) {
  const char* d = data_;
  size_t first = pos_;
  size_t total = size_ > first ? size_ - first : 0;
  n = std::max<size_t>(1, std::min(n, total / min_part_bytes()));
  // Escapes other than doubled quotes break the quote parity; comment lines
  // may hold quotes.
  if (opts_.escape != opts_.quote || opts_.comment)
    n = 1;
  starts_.assign(1, first);
  ends_.assign(n, first);
  if (n == 1)
    return 1;
  // Quote parity at each split point: quotes before it, counted per part
  // in parallel. (An escaped quote "" counts twice, keeping the parity.)
  std::vector<size_t> at(n + 1);
  for (size_t i = 0; i <= n; ++i)
    at[i] = first + total * i / n;
  std::vector<size_t> quotes(n);
  const char quote = opts_.quote;
  parallel(n, [&](size_t t) { quotes[t] = size_t(std::count(d + at[t], d + at[t + 1], quote)); });
  size_t parity = 0;
  for (size_t t = 1; t < n; ++t) {
    parity += quotes[t - 1];
    if (starts_.back() >= at[t]) { // the previous part took this one's range
      starts_.push_back(starts_.back());
      continue;
    }
    // The first record starting after the split point: past the next line
    // break outside quotes.
    bool inq = parity & 1;
    size_t p = at[t];
    for (; p < size_; ++p) {
      char c = d[p];
      if (c == quote) {
        inq = !inq;
      } else if (!inq && (c == '\n' || c == '\r')) {
        ++p;
        if (c == '\r' && p < size_ && d[p] == '\n')
          ++p;
        break;
      }
    }
    // The quotes skipped while aligning belong to the next part's count.
    starts_.push_back(p);
  }
  return n;
}

void CsvReader::check_split() const {
  for (size_t t = 0; t + 1 < starts_.size(); ++t) {
    // Only line breaks may lie between where a part's records ended and the
    // next part's start (blank lines are skipped by either).
    size_t e = ends_[t], next = starts_[t + 1];
    bool ok = true;
    for (size_t p = std::min(e, next); ok && p < std::max(e, next); ++p)
      ok = data_[p] == '\n' || data_[p] == '\r';
    if (!ok)
      retry_sequential(path_ + ": cannot find record boundaries for a parallel read");
  }
}

size_t CsvReader::column(std::string_view name) {
    for (int pass = 0; pass < 2; ++pass)
      for (size_t i = 0; i < header_.size(); ++i) {
        std::string_view h = header_[i];
        if (h.find(":<") != std::string_view::npos)
          h = h.substr(0, h.find(':'));
        if (pass == 0 ? h == name : iequals(h, name)) {
          want_ = std::max(want_, i + 1);
          return i;
        }
      }
    fail(path_ + ": missing column '" + std::string(name) + "'");
  }

namespace {
#if defined(__AVX2__)
constexpr size_t CSV_BLOCK = 32;
// Bit i: byte i of the block is a delimiter, CR, LF or quote.
inline uint32_t csv_specials(const char* p, char delim, char quote) {
  __m256i v = _mm256_loadu_si256(reinterpret_cast<const __m256i*>(p));
  __m256i m = _mm256_or_si256(
      _mm256_or_si256(_mm256_cmpeq_epi8(v, _mm256_set1_epi8(delim)), _mm256_cmpeq_epi8(v, _mm256_set1_epi8('\n'))),
      _mm256_or_si256(_mm256_cmpeq_epi8(v, _mm256_set1_epi8('\r')), _mm256_cmpeq_epi8(v, _mm256_set1_epi8(quote))));
  return uint32_t(_mm256_movemask_epi8(m));
}
#elif defined(__SSE2__)
constexpr size_t CSV_BLOCK = 16;
inline uint32_t csv_specials(const char* p, char delim, char quote) {
  __m128i v = _mm_loadu_si128(reinterpret_cast<const __m128i*>(p));
  __m128i m = _mm_or_si128(
      _mm_or_si128(_mm_cmpeq_epi8(v, _mm_set1_epi8(delim)), _mm_cmpeq_epi8(v, _mm_set1_epi8('\n'))),
      _mm_or_si128(_mm_cmpeq_epi8(v, _mm_set1_epi8('\r')), _mm_cmpeq_epi8(v, _mm_set1_epi8(quote))));
  return uint32_t(_mm_movemask_epi8(m));
}
#else
constexpr size_t CSV_BLOCK = 0;
inline uint32_t csv_specials(const char*, char, char) { return 0; }
#endif
} // namespace

// Splits an unquoted record a block at a time. Returns false (with nothing
// consumed) for records with quotes and near the end of the data; next()
// then takes the exact byte-by-byte path.
bool CsvReader::next_fast() {
  if constexpr (CSV_BLOCK == 0)
    return false;
  const char* d = data_;
  const size_t n = size_;
  const char delim = opts_.delim, quote = opts_.quote;
  size_t start = pos_;
  for (size_t p = pos_;; p += CSV_BLOCK) {
    if (n - p < CSV_BLOCK) {
      fields_.clear();
      return false;
    }
    for (uint32_t m = csv_specials(d + p, delim, quote); m; m &= m - 1) {
      size_t q = p + size_t(__builtin_ctz(m));
      char c = d[q];
      if (c == quote) {
        fields_.clear();
        return false;
      }
      // Fields past the last one needed are scanned but not stored.
      if (fields_.size() < want_)
        fields_.emplace_back(d + start, q - start);
      if (c == delim) {
        start = q + 1;
        continue;
      }
      // End of the record: LF, CR or CR LF.
      size_t e = q + 1;
      if (c == '\r' && e < n && d[e] == '\n')
        ++e;
      pos_ = e;
      return true;
    }
  }
}

bool CsvReader::next() {
    fields_.clear();
    char* d = data_;
    size_t n = size_;
    // Skip blank lines (a lone empty field is written as "" instead), and
    // comment lines.
    for (;;) {
      while (pos_ < n && (d[pos_] == '\n' || d[pos_] == '\r')) {
        if (d[pos_] == '\n')
          ++line_;
        ++pos_;
      }
      if (!opts_.comment || pos_ >= n || pos_ >= end_ || d[pos_] != opts_.comment)
        break;
      while (pos_ < n && d[pos_] != '\n')
        ++pos_;
    }
    if (pos_ >= n || pos_ >= end_)
      return false;
    ++line_;
    if (next_fast())
      return true;
    const char delim = opts_.delim, quote = opts_.quote, esc = opts_.escape;
    for (;;) {
      const bool keep = fields_.size() < want_;
      size_t start = pos_;
      if (pos_ < n && d[pos_] == quote) {
        size_t w = pos_, r = pos_ + 1;
        for (;;) {
          if (r >= n)
            fail(path_ + ":" + std::to_string(line()) + ": unterminated quote");
          if (d[r] == esc && esc != quote && r + 1 < n && (d[r + 1] == quote || d[r + 1] == esc)) {
            d[w++] = d[r + 1];
            r += 2;
            continue;
          }
          if (d[r] == quote) {
            if (esc == quote && r + 1 < n && d[r + 1] == quote) {
              d[w++] = quote;
              r += 2;
              continue;
            }
            ++r;
            break;
          }
          if (d[r] == '\n')
            ++line_;
          d[w++] = d[r++];
        }
        if (keep)
          fields_.emplace_back(d + start, w - start);
        pos_ = r;
      } else {
        while (pos_ < n && d[pos_] != delim && d[pos_] != '\n' && d[pos_] != '\r')
          ++pos_;
        if (keep)
          fields_.emplace_back(d + start, pos_ - start);
      }
      if (pos_ < n && d[pos_] == delim) {
        ++pos_;
        continue;
      }
      if (pos_ < n && d[pos_] == '\r')
        ++pos_;
      if (pos_ < n && d[pos_] == '\n')
        ++pos_;
      break;
    }
    return true;
  }

CsvWriter::CsvWriter(const char* path) : path_(path ? path : "<stdout>") {
  f_ = path ? std::fopen(path, "wb") : stdout;
  if (!f_)
    fail(std::string("cannot write ") + path);
  new_block(0);
}

void CsvWriter::new_block(size_t n) {
  size_t cap = std::max(BLOCK, n + 4096);
  cur_.reset(new char[cap]);
  p_ = row_ = cur_.get();
  lim_ = p_ + cap;
}

void CsvWriter::write(const char* d, size_t n) {
  if (n && std::fwrite(d, 1, n, f_) != n)
    fail("write error on " + path_);
}

void CsvWriter::next_block(size_t n) {
  const size_t whole = size_t(row_ - cur_.get()), part = size_t(p_ - row_);
  if (!memory_ && part + n + 4096 <= BLOCK) {
    // Write the whole rows; move the current row's start to the front.
    write(cur_.get(), whole);
    std::memmove(cur_.get(), row_, part);
    row_ = cur_.get();
    p_ = row_ + part;
    lim_ = cur_.get() + BLOCK;
    return;
  }
  std::unique_ptr<char[]> old = std::move(cur_);
  new_block(part + n);
  std::memcpy(p_, old.get() + whole, part);
  p_ += part;
  if (memory_)
    done_.push_back(Block{std::move(old), whole});
  else
    write(old.get(), whole);
}

void CsvWriter::field(std::string_view v) {
  if (v.find_first_of(",\"\r\n") == std::string_view::npos) {
    put_raw(v);
    return;
  }
  room(2 * v.size() + 3);
  *p_++ = '"';
  for (char c : v) {
    if (c == '"')
      *p_++ = '"';
    *p_++ = c;
  }
  *p_++ = '"';
  *p_++ = ',';
}

void CsvWriter::absorb(CsvWriter& o) {
  write(cur_.get(), size_t(p_ - cur_.get()));
  p_ = row_ = cur_.get();
  for (auto& b : o.done_)
    write(b.data.get(), b.size);
  write(o.cur_.get(), size_t(o.row_ - o.cur_.get()));
  o.done_.clear();
  o.p_ = o.row_ = o.cur_.get();
}

void CsvWriter::close() {
  if (!f_)
    return;
  write(cur_.get(), size_t(p_ - cur_.get()));
  p_ = row_ = cur_.get();
  if (f_ != stdout)
    std::fclose(f_);
  else
    std::fflush(f_);
  f_ = nullptr;
}

// The current record's line: in a part, line_ counts from the part's start.
size_t CsvReader::line() const {
  if (!base_)
    return line_;
  return size_t(std::count(data_, data_ + start_, '\n')) + line_;
}

void CsvReader::invalid(std::string_view s, const char* col) const {
  fail(path_ + ":" + std::to_string(line()) + ": invalid value '" + std::string(s) +
       "' for column '" + col + "' (the file changed since it was compiled? rebuild)");
}

void CsvReader::missing(const char* col) const {
  fail(path_ + ":" + std::to_string(line()) + ": missing value for '" + col + "'");
}

std::string dec_text(__int128 v, int scale) {
  if (scale == 0)
    return i128_text(v);
  bool neg = v < 0;
  std::string digits = i128_text(neg ? -v : v);
  if (digits.size() <= size_t(scale))
    digits.insert(0, size_t(scale) + 1 - digits.size(), '0');
  digits.insert(digits.size() - scale, 1, '.');
  return neg ? "-" + digits : digits;
}


// ------------------------------------------------------------ UTF-8 helpers

static uint32_t utf8_next(std::string_view s, size_t& i) {
  unsigned char c = (unsigned char)s[i++];
  if (c < 0x80)
    return c;
  int n = c >= 0xF0 ? 3 : c >= 0xE0 ? 2 : c >= 0xC0 ? 1 : 0;
  uint32_t cp = c & (0x3F >> n);
  for (; n > 0 && i < s.size() && utf8_cont(s[i]); --n)
    cp = (cp << 6) | ((unsigned char)s[i++] & 0x3F);
  return cp;
}

static void utf8_put(std::string& out, uint32_t cp) {
  if (cp < 0x80) {
    out.push_back(char(cp));
  } else if (cp < 0x800) {
    out.push_back(char(0xC0 | (cp >> 6)));
    out.push_back(char(0x80 | (cp & 0x3F)));
  } else if (cp < 0x10000) {
    out.push_back(char(0xE0 | (cp >> 12)));
    out.push_back(char(0x80 | ((cp >> 6) & 0x3F)));
    out.push_back(char(0x80 | (cp & 0x3F)));
  } else {
    out.push_back(char(0xF0 | (cp >> 18)));
    out.push_back(char(0x80 | ((cp >> 12) & 0x3F)));
    out.push_back(char(0x80 | ((cp >> 6) & 0x3F)));
    out.push_back(char(0x80 | (cp & 0x3F)));
  }
}

static std::vector<uint32_t> code_points(std::string_view s) {
  std::vector<uint32_t> r;
  for (size_t i = 0; i < s.size();)
    r.push_back(utf8_next(s, i));
  return r;
}

// BEGIN CASE TABLES (generated by tests/duckdb/tools/gen_case_tables.py)
// upper(): 1451 code points, sorted by source
static const uint32_t CASE_UPPER[][2] = {
    {0x61, 0x41}, {0x62, 0x42}, {0x63, 0x43}, {0x64, 0x44}, {0x65, 0x45}, {0x66, 0x46},
    {0x67, 0x47}, {0x68, 0x48}, {0x69, 0x49}, {0x6A, 0x4A}, {0x6B, 0x4B}, {0x6C, 0x4C},
    {0x6D, 0x4D}, {0x6E, 0x4E}, {0x6F, 0x4F}, {0x70, 0x50}, {0x71, 0x51}, {0x72, 0x52},
    {0x73, 0x53}, {0x74, 0x54}, {0x75, 0x55}, {0x76, 0x56}, {0x77, 0x57}, {0x78, 0x58},
    {0x79, 0x59}, {0x7A, 0x5A}, {0xB5, 0x39C}, {0xDF, 0x1E9E}, {0xE0, 0xC0}, {0xE1, 0xC1},
    {0xE2, 0xC2}, {0xE3, 0xC3}, {0xE4, 0xC4}, {0xE5, 0xC5}, {0xE6, 0xC6}, {0xE7, 0xC7},
    {0xE8, 0xC8}, {0xE9, 0xC9}, {0xEA, 0xCA}, {0xEB, 0xCB}, {0xEC, 0xCC}, {0xED, 0xCD},
    {0xEE, 0xCE}, {0xEF, 0xCF}, {0xF0, 0xD0}, {0xF1, 0xD1}, {0xF2, 0xD2}, {0xF3, 0xD3},
    {0xF4, 0xD4}, {0xF5, 0xD5}, {0xF6, 0xD6}, {0xF8, 0xD8}, {0xF9, 0xD9}, {0xFA, 0xDA},
    {0xFB, 0xDB}, {0xFC, 0xDC}, {0xFD, 0xDD}, {0xFE, 0xDE}, {0xFF, 0x178}, {0x101, 0x100},
    {0x103, 0x102}, {0x105, 0x104}, {0x107, 0x106}, {0x109, 0x108}, {0x10B, 0x10A}, {0x10D, 0x10C},
    {0x10F, 0x10E}, {0x111, 0x110}, {0x113, 0x112}, {0x115, 0x114}, {0x117, 0x116}, {0x119, 0x118},
    {0x11B, 0x11A}, {0x11D, 0x11C}, {0x11F, 0x11E}, {0x121, 0x120}, {0x123, 0x122}, {0x125, 0x124},
    {0x127, 0x126}, {0x129, 0x128}, {0x12B, 0x12A}, {0x12D, 0x12C}, {0x12F, 0x12E}, {0x131, 0x49},
    {0x133, 0x132}, {0x135, 0x134}, {0x137, 0x136}, {0x13A, 0x139}, {0x13C, 0x13B}, {0x13E, 0x13D},
    {0x140, 0x13F}, {0x142, 0x141}, {0x144, 0x143}, {0x146, 0x145}, {0x148, 0x147}, {0x14B, 0x14A},
    {0x14D, 0x14C}, {0x14F, 0x14E}, {0x151, 0x150}, {0x153, 0x152}, {0x155, 0x154}, {0x157, 0x156},
    {0x159, 0x158}, {0x15B, 0x15A}, {0x15D, 0x15C}, {0x15F, 0x15E}, {0x161, 0x160}, {0x163, 0x162},
    {0x165, 0x164}, {0x167, 0x166}, {0x169, 0x168}, {0x16B, 0x16A}, {0x16D, 0x16C}, {0x16F, 0x16E},
    {0x171, 0x170}, {0x173, 0x172}, {0x175, 0x174}, {0x177, 0x176}, {0x17A, 0x179}, {0x17C, 0x17B},
    {0x17E, 0x17D}, {0x17F, 0x53}, {0x180, 0x243}, {0x183, 0x182}, {0x185, 0x184}, {0x188, 0x187},
    {0x18C, 0x18B}, {0x192, 0x191}, {0x195, 0x1F6}, {0x199, 0x198}, {0x19A, 0x23D}, {0x19E, 0x220},
    {0x1A1, 0x1A0}, {0x1A3, 0x1A2}, {0x1A5, 0x1A4}, {0x1A8, 0x1A7}, {0x1AD, 0x1AC}, {0x1B0, 0x1AF},
    {0x1B4, 0x1B3}, {0x1B6, 0x1B5}, {0x1B9, 0x1B8}, {0x1BD, 0x1BC}, {0x1BF, 0x1F7}, {0x1C5, 0x1C4},
    {0x1C6, 0x1C4}, {0x1C8, 0x1C7}, {0x1C9, 0x1C7}, {0x1CB, 0x1CA}, {0x1CC, 0x1CA}, {0x1CE, 0x1CD},
    {0x1D0, 0x1CF}, {0x1D2, 0x1D1}, {0x1D4, 0x1D3}, {0x1D6, 0x1D5}, {0x1D8, 0x1D7}, {0x1DA, 0x1D9},
    {0x1DC, 0x1DB}, {0x1DD, 0x18E}, {0x1DF, 0x1DE}, {0x1E1, 0x1E0}, {0x1E3, 0x1E2}, {0x1E5, 0x1E4},
    {0x1E7, 0x1E6}, {0x1E9, 0x1E8}, {0x1EB, 0x1EA}, {0x1ED, 0x1EC}, {0x1EF, 0x1EE}, {0x1F2, 0x1F1},
    {0x1F3, 0x1F1}, {0x1F5, 0x1F4}, {0x1F9, 0x1F8}, {0x1FB, 0x1FA}, {0x1FD, 0x1FC}, {0x1FF, 0x1FE},
    {0x201, 0x200}, {0x203, 0x202}, {0x205, 0x204}, {0x207, 0x206}, {0x209, 0x208}, {0x20B, 0x20A},
    {0x20D, 0x20C}, {0x20F, 0x20E}, {0x211, 0x210}, {0x213, 0x212}, {0x215, 0x214}, {0x217, 0x216},
    {0x219, 0x218}, {0x21B, 0x21A}, {0x21D, 0x21C}, {0x21F, 0x21E}, {0x223, 0x222}, {0x225, 0x224},
    {0x227, 0x226}, {0x229, 0x228}, {0x22B, 0x22A}, {0x22D, 0x22C}, {0x22F, 0x22E}, {0x231, 0x230},
    {0x233, 0x232}, {0x23C, 0x23B}, {0x23F, 0x2C7E}, {0x240, 0x2C7F}, {0x242, 0x241},
    {0x247, 0x246}, {0x249, 0x248}, {0x24B, 0x24A}, {0x24D, 0x24C}, {0x24F, 0x24E},
    {0x250, 0x2C6F}, {0x251, 0x2C6D}, {0x252, 0x2C70}, {0x253, 0x181}, {0x254, 0x186},
    {0x256, 0x189}, {0x257, 0x18A}, {0x259, 0x18F}, {0x25B, 0x190}, {0x25C, 0xA7AB},
    {0x260, 0x193}, {0x261, 0xA7AC}, {0x263, 0x194}, {0x265, 0xA78D}, {0x266, 0xA7AA},
    {0x268, 0x197}, {0x269, 0x196}, {0x26A, 0xA7AE}, {0x26B, 0x2C62}, {0x26C, 0xA7AD},
    {0x26F, 0x19C}, {0x271, 0x2C6E}, {0x272, 0x19D}, {0x275, 0x19F}, {0x27D, 0x2C64},
    {0x280, 0x1A6}, {0x282, 0xA7C5}, {0x283, 0x1A9}, {0x287, 0xA7B1}, {0x288, 0x1AE},
    {0x289, 0x244}, {0x28A, 0x1B1}, {0x28B, 0x1B2}, {0x28C, 0x245}, {0x292, 0x1B7},
    {0x29D, 0xA7B2}, {0x29E, 0xA7B0}, {0x345, 0x399}, {0x371, 0x370}, {0x373, 0x372},
    {0x377, 0x376}, {0x37B, 0x3FD}, {0x37C, 0x3FE}, {0x37D, 0x3FF}, {0x3AC, 0x386}, {0x3AD, 0x388},
    {0x3AE, 0x389}, {0x3AF, 0x38A}, {0x3B1, 0x391}, {0x3B2, 0x392}, {0x3B3, 0x393}, {0x3B4, 0x394},
    {0x3B5, 0x395}, {0x3B6, 0x396}, {0x3B7, 0x397}, {0x3B8, 0x398}, {0x3B9, 0x399}, {0x3BA, 0x39A},
    {0x3BB, 0x39B}, {0x3BC, 0x39C}, {0x3BD, 0x39D}, {0x3BE, 0x39E}, {0x3BF, 0x39F}, {0x3C0, 0x3A0},
    {0x3C1, 0x3A1}, {0x3C2, 0x3A3}, {0x3C3, 0x3A3}, {0x3C4, 0x3A4}, {0x3C5, 0x3A5}, {0x3C6, 0x3A6},
    {0x3C7, 0x3A7}, {0x3C8, 0x3A8}, {0x3C9, 0x3A9}, {0x3CA, 0x3AA}, {0x3CB, 0x3AB}, {0x3CC, 0x38C},
    {0x3CD, 0x38E}, {0x3CE, 0x38F}, {0x3D0, 0x392}, {0x3D1, 0x398}, {0x3D5, 0x3A6}, {0x3D6, 0x3A0},
    {0x3D7, 0x3CF}, {0x3D9, 0x3D8}, {0x3DB, 0x3DA}, {0x3DD, 0x3DC}, {0x3DF, 0x3DE}, {0x3E1, 0x3E0},
    {0x3E3, 0x3E2}, {0x3E5, 0x3E4}, {0x3E7, 0x3E6}, {0x3E9, 0x3E8}, {0x3EB, 0x3EA}, {0x3ED, 0x3EC},
    {0x3EF, 0x3EE}, {0x3F0, 0x39A}, {0x3F1, 0x3A1}, {0x3F2, 0x3F9}, {0x3F3, 0x37F}, {0x3F5, 0x395},
    {0x3F8, 0x3F7}, {0x3FB, 0x3FA}, {0x430, 0x410}, {0x431, 0x411}, {0x432, 0x412}, {0x433, 0x413},
    {0x434, 0x414}, {0x435, 0x415}, {0x436, 0x416}, {0x437, 0x417}, {0x438, 0x418}, {0x439, 0x419},
    {0x43A, 0x41A}, {0x43B, 0x41B}, {0x43C, 0x41C}, {0x43D, 0x41D}, {0x43E, 0x41E}, {0x43F, 0x41F},
    {0x440, 0x420}, {0x441, 0x421}, {0x442, 0x422}, {0x443, 0x423}, {0x444, 0x424}, {0x445, 0x425},
    {0x446, 0x426}, {0x447, 0x427}, {0x448, 0x428}, {0x449, 0x429}, {0x44A, 0x42A}, {0x44B, 0x42B},
    {0x44C, 0x42C}, {0x44D, 0x42D}, {0x44E, 0x42E}, {0x44F, 0x42F}, {0x450, 0x400}, {0x451, 0x401},
    {0x452, 0x402}, {0x453, 0x403}, {0x454, 0x404}, {0x455, 0x405}, {0x456, 0x406}, {0x457, 0x407},
    {0x458, 0x408}, {0x459, 0x409}, {0x45A, 0x40A}, {0x45B, 0x40B}, {0x45C, 0x40C}, {0x45D, 0x40D},
    {0x45E, 0x40E}, {0x45F, 0x40F}, {0x461, 0x460}, {0x463, 0x462}, {0x465, 0x464}, {0x467, 0x466},
    {0x469, 0x468}, {0x46B, 0x46A}, {0x46D, 0x46C}, {0x46F, 0x46E}, {0x471, 0x470}, {0x473, 0x472},
    {0x475, 0x474}, {0x477, 0x476}, {0x479, 0x478}, {0x47B, 0x47A}, {0x47D, 0x47C}, {0x47F, 0x47E},
    {0x481, 0x480}, {0x48B, 0x48A}, {0x48D, 0x48C}, {0x48F, 0x48E}, {0x491, 0x490}, {0x493, 0x492},
    {0x495, 0x494}, {0x497, 0x496}, {0x499, 0x498}, {0x49B, 0x49A}, {0x49D, 0x49C}, {0x49F, 0x49E},
    {0x4A1, 0x4A0}, {0x4A3, 0x4A2}, {0x4A5, 0x4A4}, {0x4A7, 0x4A6}, {0x4A9, 0x4A8}, {0x4AB, 0x4AA},
    {0x4AD, 0x4AC}, {0x4AF, 0x4AE}, {0x4B1, 0x4B0}, {0x4B3, 0x4B2}, {0x4B5, 0x4B4}, {0x4B7, 0x4B6},
    {0x4B9, 0x4B8}, {0x4BB, 0x4BA}, {0x4BD, 0x4BC}, {0x4BF, 0x4BE}, {0x4C2, 0x4C1}, {0x4C4, 0x4C3},
    {0x4C6, 0x4C5}, {0x4C8, 0x4C7}, {0x4CA, 0x4C9}, {0x4CC, 0x4CB}, {0x4CE, 0x4CD}, {0x4CF, 0x4C0},
    {0x4D1, 0x4D0}, {0x4D3, 0x4D2}, {0x4D5, 0x4D4}, {0x4D7, 0x4D6}, {0x4D9, 0x4D8}, {0x4DB, 0x4DA},
    {0x4DD, 0x4DC}, {0x4DF, 0x4DE}, {0x4E1, 0x4E0}, {0x4E3, 0x4E2}, {0x4E5, 0x4E4}, {0x4E7, 0x4E6},
    {0x4E9, 0x4E8}, {0x4EB, 0x4EA}, {0x4ED, 0x4EC}, {0x4EF, 0x4EE}, {0x4F1, 0x4F0}, {0x4F3, 0x4F2},
    {0x4F5, 0x4F4}, {0x4F7, 0x4F6}, {0x4F9, 0x4F8}, {0x4FB, 0x4FA}, {0x4FD, 0x4FC}, {0x4FF, 0x4FE},
    {0x501, 0x500}, {0x503, 0x502}, {0x505, 0x504}, {0x507, 0x506}, {0x509, 0x508}, {0x50B, 0x50A},
    {0x50D, 0x50C}, {0x50F, 0x50E}, {0x511, 0x510}, {0x513, 0x512}, {0x515, 0x514}, {0x517, 0x516},
    {0x519, 0x518}, {0x51B, 0x51A}, {0x51D, 0x51C}, {0x51F, 0x51E}, {0x521, 0x520}, {0x523, 0x522},
    {0x525, 0x524}, {0x527, 0x526}, {0x529, 0x528}, {0x52B, 0x52A}, {0x52D, 0x52C}, {0x52F, 0x52E},
    {0x561, 0x531}, {0x562, 0x532}, {0x563, 0x533}, {0x564, 0x534}, {0x565, 0x535}, {0x566, 0x536},
    {0x567, 0x537}, {0x568, 0x538}, {0x569, 0x539}, {0x56A, 0x53A}, {0x56B, 0x53B}, {0x56C, 0x53C},
    {0x56D, 0x53D}, {0x56E, 0x53E}, {0x56F, 0x53F}, {0x570, 0x540}, {0x571, 0x541}, {0x572, 0x542},
    {0x573, 0x543}, {0x574, 0x544}, {0x575, 0x545}, {0x576, 0x546}, {0x577, 0x547}, {0x578, 0x548},
    {0x579, 0x549}, {0x57A, 0x54A}, {0x57B, 0x54B}, {0x57C, 0x54C}, {0x57D, 0x54D}, {0x57E, 0x54E},
    {0x57F, 0x54F}, {0x580, 0x550}, {0x581, 0x551}, {0x582, 0x552}, {0x583, 0x553}, {0x584, 0x554},
    {0x585, 0x555}, {0x586, 0x556}, {0x10D0, 0x1C90}, {0x10D1, 0x1C91}, {0x10D2, 0x1C92},
    {0x10D3, 0x1C93}, {0x10D4, 0x1C94}, {0x10D5, 0x1C95}, {0x10D6, 0x1C96}, {0x10D7, 0x1C97},
    {0x10D8, 0x1C98}, {0x10D9, 0x1C99}, {0x10DA, 0x1C9A}, {0x10DB, 0x1C9B}, {0x10DC, 0x1C9C},
    {0x10DD, 0x1C9D}, {0x10DE, 0x1C9E}, {0x10DF, 0x1C9F}, {0x10E0, 0x1CA0}, {0x10E1, 0x1CA1},
    {0x10E2, 0x1CA2}, {0x10E3, 0x1CA3}, {0x10E4, 0x1CA4}, {0x10E5, 0x1CA5}, {0x10E6, 0x1CA6},
    {0x10E7, 0x1CA7}, {0x10E8, 0x1CA8}, {0x10E9, 0x1CA9}, {0x10EA, 0x1CAA}, {0x10EB, 0x1CAB},
    {0x10EC, 0x1CAC}, {0x10ED, 0x1CAD}, {0x10EE, 0x1CAE}, {0x10EF, 0x1CAF}, {0x10F0, 0x1CB0},
    {0x10F1, 0x1CB1}, {0x10F2, 0x1CB2}, {0x10F3, 0x1CB3}, {0x10F4, 0x1CB4}, {0x10F5, 0x1CB5},
    {0x10F6, 0x1CB6}, {0x10F7, 0x1CB7}, {0x10F8, 0x1CB8}, {0x10F9, 0x1CB9}, {0x10FA, 0x1CBA},
    {0x10FD, 0x1CBD}, {0x10FE, 0x1CBE}, {0x10FF, 0x1CBF}, {0x13F8, 0x13F0}, {0x13F9, 0x13F1},
    {0x13FA, 0x13F2}, {0x13FB, 0x13F3}, {0x13FC, 0x13F4}, {0x13FD, 0x13F5}, {0x1C80, 0x412},
    {0x1C81, 0x414}, {0x1C82, 0x41E}, {0x1C83, 0x421}, {0x1C84, 0x422}, {0x1C85, 0x422},
    {0x1C86, 0x42A}, {0x1C87, 0x462}, {0x1C88, 0xA64A}, {0x1D79, 0xA77D}, {0x1D7D, 0x2C63},
    {0x1D8E, 0xA7C6}, {0x1E01, 0x1E00}, {0x1E03, 0x1E02}, {0x1E05, 0x1E04}, {0x1E07, 0x1E06},
    {0x1E09, 0x1E08}, {0x1E0B, 0x1E0A}, {0x1E0D, 0x1E0C}, {0x1E0F, 0x1E0E}, {0x1E11, 0x1E10},
    {0x1E13, 0x1E12}, {0x1E15, 0x1E14}, {0x1E17, 0x1E16}, {0x1E19, 0x1E18}, {0x1E1B, 0x1E1A},
    {0x1E1D, 0x1E1C}, {0x1E1F, 0x1E1E}, {0x1E21, 0x1E20}, {0x1E23, 0x1E22}, {0x1E25, 0x1E24},
    {0x1E27, 0x1E26}, {0x1E29, 0x1E28}, {0x1E2B, 0x1E2A}, {0x1E2D, 0x1E2C}, {0x1E2F, 0x1E2E},
    {0x1E31, 0x1E30}, {0x1E33, 0x1E32}, {0x1E35, 0x1E34}, {0x1E37, 0x1E36}, {0x1E39, 0x1E38},
    {0x1E3B, 0x1E3A}, {0x1E3D, 0x1E3C}, {0x1E3F, 0x1E3E}, {0x1E41, 0x1E40}, {0x1E43, 0x1E42},
    {0x1E45, 0x1E44}, {0x1E47, 0x1E46}, {0x1E49, 0x1E48}, {0x1E4B, 0x1E4A}, {0x1E4D, 0x1E4C},
    {0x1E4F, 0x1E4E}, {0x1E51, 0x1E50}, {0x1E53, 0x1E52}, {0x1E55, 0x1E54}, {0x1E57, 0x1E56},
    {0x1E59, 0x1E58}, {0x1E5B, 0x1E5A}, {0x1E5D, 0x1E5C}, {0x1E5F, 0x1E5E}, {0x1E61, 0x1E60},
    {0x1E63, 0x1E62}, {0x1E65, 0x1E64}, {0x1E67, 0x1E66}, {0x1E69, 0x1E68}, {0x1E6B, 0x1E6A},
    {0x1E6D, 0x1E6C}, {0x1E6F, 0x1E6E}, {0x1E71, 0x1E70}, {0x1E73, 0x1E72}, {0x1E75, 0x1E74},
    {0x1E77, 0x1E76}, {0x1E79, 0x1E78}, {0x1E7B, 0x1E7A}, {0x1E7D, 0x1E7C}, {0x1E7F, 0x1E7E},
    {0x1E81, 0x1E80}, {0x1E83, 0x1E82}, {0x1E85, 0x1E84}, {0x1E87, 0x1E86}, {0x1E89, 0x1E88},
    {0x1E8B, 0x1E8A}, {0x1E8D, 0x1E8C}, {0x1E8F, 0x1E8E}, {0x1E91, 0x1E90}, {0x1E93, 0x1E92},
    {0x1E95, 0x1E94}, {0x1E9B, 0x1E60}, {0x1EA1, 0x1EA0}, {0x1EA3, 0x1EA2}, {0x1EA5, 0x1EA4},
    {0x1EA7, 0x1EA6}, {0x1EA9, 0x1EA8}, {0x1EAB, 0x1EAA}, {0x1EAD, 0x1EAC}, {0x1EAF, 0x1EAE},
    {0x1EB1, 0x1EB0}, {0x1EB3, 0x1EB2}, {0x1EB5, 0x1EB4}, {0x1EB7, 0x1EB6}, {0x1EB9, 0x1EB8},
    {0x1EBB, 0x1EBA}, {0x1EBD, 0x1EBC}, {0x1EBF, 0x1EBE}, {0x1EC1, 0x1EC0}, {0x1EC3, 0x1EC2},
    {0x1EC5, 0x1EC4}, {0x1EC7, 0x1EC6}, {0x1EC9, 0x1EC8}, {0x1ECB, 0x1ECA}, {0x1ECD, 0x1ECC},
    {0x1ECF, 0x1ECE}, {0x1ED1, 0x1ED0}, {0x1ED3, 0x1ED2}, {0x1ED5, 0x1ED4}, {0x1ED7, 0x1ED6},
    {0x1ED9, 0x1ED8}, {0x1EDB, 0x1EDA}, {0x1EDD, 0x1EDC}, {0x1EDF, 0x1EDE}, {0x1EE1, 0x1EE0},
    {0x1EE3, 0x1EE2}, {0x1EE5, 0x1EE4}, {0x1EE7, 0x1EE6}, {0x1EE9, 0x1EE8}, {0x1EEB, 0x1EEA},
    {0x1EED, 0x1EEC}, {0x1EEF, 0x1EEE}, {0x1EF1, 0x1EF0}, {0x1EF3, 0x1EF2}, {0x1EF5, 0x1EF4},
    {0x1EF7, 0x1EF6}, {0x1EF9, 0x1EF8}, {0x1EFB, 0x1EFA}, {0x1EFD, 0x1EFC}, {0x1EFF, 0x1EFE},
    {0x1F00, 0x1F08}, {0x1F01, 0x1F09}, {0x1F02, 0x1F0A}, {0x1F03, 0x1F0B}, {0x1F04, 0x1F0C},
    {0x1F05, 0x1F0D}, {0x1F06, 0x1F0E}, {0x1F07, 0x1F0F}, {0x1F10, 0x1F18}, {0x1F11, 0x1F19},
    {0x1F12, 0x1F1A}, {0x1F13, 0x1F1B}, {0x1F14, 0x1F1C}, {0x1F15, 0x1F1D}, {0x1F20, 0x1F28},
    {0x1F21, 0x1F29}, {0x1F22, 0x1F2A}, {0x1F23, 0x1F2B}, {0x1F24, 0x1F2C}, {0x1F25, 0x1F2D},
    {0x1F26, 0x1F2E}, {0x1F27, 0x1F2F}, {0x1F30, 0x1F38}, {0x1F31, 0x1F39}, {0x1F32, 0x1F3A},
    {0x1F33, 0x1F3B}, {0x1F34, 0x1F3C}, {0x1F35, 0x1F3D}, {0x1F36, 0x1F3E}, {0x1F37, 0x1F3F},
    {0x1F40, 0x1F48}, {0x1F41, 0x1F49}, {0x1F42, 0x1F4A}, {0x1F43, 0x1F4B}, {0x1F44, 0x1F4C},
    {0x1F45, 0x1F4D}, {0x1F51, 0x1F59}, {0x1F53, 0x1F5B}, {0x1F55, 0x1F5D}, {0x1F57, 0x1F5F},
    {0x1F60, 0x1F68}, {0x1F61, 0x1F69}, {0x1F62, 0x1F6A}, {0x1F63, 0x1F6B}, {0x1F64, 0x1F6C},
    {0x1F65, 0x1F6D}, {0x1F66, 0x1F6E}, {0x1F67, 0x1F6F}, {0x1F70, 0x1FBA}, {0x1F71, 0x1FBB},
    {0x1F72, 0x1FC8}, {0x1F73, 0x1FC9}, {0x1F74, 0x1FCA}, {0x1F75, 0x1FCB}, {0x1F76, 0x1FDA},
    {0x1F77, 0x1FDB}, {0x1F78, 0x1FF8}, {0x1F79, 0x1FF9}, {0x1F7A, 0x1FEA}, {0x1F7B, 0x1FEB},
    {0x1F7C, 0x1FFA}, {0x1F7D, 0x1FFB}, {0x1F80, 0x1F88}, {0x1F81, 0x1F89}, {0x1F82, 0x1F8A},
    {0x1F83, 0x1F8B}, {0x1F84, 0x1F8C}, {0x1F85, 0x1F8D}, {0x1F86, 0x1F8E}, {0x1F87, 0x1F8F},
    {0x1F90, 0x1F98}, {0x1F91, 0x1F99}, {0x1F92, 0x1F9A}, {0x1F93, 0x1F9B}, {0x1F94, 0x1F9C},
    {0x1F95, 0x1F9D}, {0x1F96, 0x1F9E}, {0x1F97, 0x1F9F}, {0x1FA0, 0x1FA8}, {0x1FA1, 0x1FA9},
    {0x1FA2, 0x1FAA}, {0x1FA3, 0x1FAB}, {0x1FA4, 0x1FAC}, {0x1FA5, 0x1FAD}, {0x1FA6, 0x1FAE},
    {0x1FA7, 0x1FAF}, {0x1FB0, 0x1FB8}, {0x1FB1, 0x1FB9}, {0x1FB3, 0x1FBC}, {0x1FBE, 0x399},
    {0x1FC3, 0x1FCC}, {0x1FD0, 0x1FD8}, {0x1FD1, 0x1FD9}, {0x1FE0, 0x1FE8}, {0x1FE1, 0x1FE9},
    {0x1FE5, 0x1FEC}, {0x1FF3, 0x1FFC}, {0x214E, 0x2132}, {0x2170, 0x2160}, {0x2171, 0x2161},
    {0x2172, 0x2162}, {0x2173, 0x2163}, {0x2174, 0x2164}, {0x2175, 0x2165}, {0x2176, 0x2166},
    {0x2177, 0x2167}, {0x2178, 0x2168}, {0x2179, 0x2169}, {0x217A, 0x216A}, {0x217B, 0x216B},
    {0x217C, 0x216C}, {0x217D, 0x216D}, {0x217E, 0x216E}, {0x217F, 0x216F}, {0x2184, 0x2183},
    {0x24D0, 0x24B6}, {0x24D1, 0x24B7}, {0x24D2, 0x24B8}, {0x24D3, 0x24B9}, {0x24D4, 0x24BA},
    {0x24D5, 0x24BB}, {0x24D6, 0x24BC}, {0x24D7, 0x24BD}, {0x24D8, 0x24BE}, {0x24D9, 0x24BF},
    {0x24DA, 0x24C0}, {0x24DB, 0x24C1}, {0x24DC, 0x24C2}, {0x24DD, 0x24C3}, {0x24DE, 0x24C4},
    {0x24DF, 0x24C5}, {0x24E0, 0x24C6}, {0x24E1, 0x24C7}, {0x24E2, 0x24C8}, {0x24E3, 0x24C9},
    {0x24E4, 0x24CA}, {0x24E5, 0x24CB}, {0x24E6, 0x24CC}, {0x24E7, 0x24CD}, {0x24E8, 0x24CE},
    {0x24E9, 0x24CF}, {0x2C30, 0x2C00}, {0x2C31, 0x2C01}, {0x2C32, 0x2C02}, {0x2C33, 0x2C03},
    {0x2C34, 0x2C04}, {0x2C35, 0x2C05}, {0x2C36, 0x2C06}, {0x2C37, 0x2C07}, {0x2C38, 0x2C08},
    {0x2C39, 0x2C09}, {0x2C3A, 0x2C0A}, {0x2C3B, 0x2C0B}, {0x2C3C, 0x2C0C}, {0x2C3D, 0x2C0D},
    {0x2C3E, 0x2C0E}, {0x2C3F, 0x2C0F}, {0x2C40, 0x2C10}, {0x2C41, 0x2C11}, {0x2C42, 0x2C12},
    {0x2C43, 0x2C13}, {0x2C44, 0x2C14}, {0x2C45, 0x2C15}, {0x2C46, 0x2C16}, {0x2C47, 0x2C17},
    {0x2C48, 0x2C18}, {0x2C49, 0x2C19}, {0x2C4A, 0x2C1A}, {0x2C4B, 0x2C1B}, {0x2C4C, 0x2C1C},
    {0x2C4D, 0x2C1D}, {0x2C4E, 0x2C1E}, {0x2C4F, 0x2C1F}, {0x2C50, 0x2C20}, {0x2C51, 0x2C21},
    {0x2C52, 0x2C22}, {0x2C53, 0x2C23}, {0x2C54, 0x2C24}, {0x2C55, 0x2C25}, {0x2C56, 0x2C26},
    {0x2C57, 0x2C27}, {0x2C58, 0x2C28}, {0x2C59, 0x2C29}, {0x2C5A, 0x2C2A}, {0x2C5B, 0x2C2B},
    {0x2C5C, 0x2C2C}, {0x2C5D, 0x2C2D}, {0x2C5E, 0x2C2E}, {0x2C5F, 0x2C2F}, {0x2C61, 0x2C60},
    {0x2C65, 0x23A}, {0x2C66, 0x23E}, {0x2C68, 0x2C67}, {0x2C6A, 0x2C69}, {0x2C6C, 0x2C6B},
    {0x2C73, 0x2C72}, {0x2C76, 0x2C75}, {0x2C81, 0x2C80}, {0x2C83, 0x2C82}, {0x2C85, 0x2C84},
    {0x2C87, 0x2C86}, {0x2C89, 0x2C88}, {0x2C8B, 0x2C8A}, {0x2C8D, 0x2C8C}, {0x2C8F, 0x2C8E},
    {0x2C91, 0x2C90}, {0x2C93, 0x2C92}, {0x2C95, 0x2C94}, {0x2C97, 0x2C96}, {0x2C99, 0x2C98},
    {0x2C9B, 0x2C9A}, {0x2C9D, 0x2C9C}, {0x2C9F, 0x2C9E}, {0x2CA1, 0x2CA0}, {0x2CA3, 0x2CA2},
    {0x2CA5, 0x2CA4}, {0x2CA7, 0x2CA6}, {0x2CA9, 0x2CA8}, {0x2CAB, 0x2CAA}, {0x2CAD, 0x2CAC},
    {0x2CAF, 0x2CAE}, {0x2CB1, 0x2CB0}, {0x2CB3, 0x2CB2}, {0x2CB5, 0x2CB4}, {0x2CB7, 0x2CB6},
    {0x2CB9, 0x2CB8}, {0x2CBB, 0x2CBA}, {0x2CBD, 0x2CBC}, {0x2CBF, 0x2CBE}, {0x2CC1, 0x2CC0},
    {0x2CC3, 0x2CC2}, {0x2CC5, 0x2CC4}, {0x2CC7, 0x2CC6}, {0x2CC9, 0x2CC8}, {0x2CCB, 0x2CCA},
    {0x2CCD, 0x2CCC}, {0x2CCF, 0x2CCE}, {0x2CD1, 0x2CD0}, {0x2CD3, 0x2CD2}, {0x2CD5, 0x2CD4},
    {0x2CD7, 0x2CD6}, {0x2CD9, 0x2CD8}, {0x2CDB, 0x2CDA}, {0x2CDD, 0x2CDC}, {0x2CDF, 0x2CDE},
    {0x2CE1, 0x2CE0}, {0x2CE3, 0x2CE2}, {0x2CEC, 0x2CEB}, {0x2CEE, 0x2CED}, {0x2CF3, 0x2CF2},
    {0x2D00, 0x10A0}, {0x2D01, 0x10A1}, {0x2D02, 0x10A2}, {0x2D03, 0x10A3}, {0x2D04, 0x10A4},
    {0x2D05, 0x10A5}, {0x2D06, 0x10A6}, {0x2D07, 0x10A7}, {0x2D08, 0x10A8}, {0x2D09, 0x10A9},
    {0x2D0A, 0x10AA}, {0x2D0B, 0x10AB}, {0x2D0C, 0x10AC}, {0x2D0D, 0x10AD}, {0x2D0E, 0x10AE},
    {0x2D0F, 0x10AF}, {0x2D10, 0x10B0}, {0x2D11, 0x10B1}, {0x2D12, 0x10B2}, {0x2D13, 0x10B3},
    {0x2D14, 0x10B4}, {0x2D15, 0x10B5}, {0x2D16, 0x10B6}, {0x2D17, 0x10B7}, {0x2D18, 0x10B8},
    {0x2D19, 0x10B9}, {0x2D1A, 0x10BA}, {0x2D1B, 0x10BB}, {0x2D1C, 0x10BC}, {0x2D1D, 0x10BD},
    {0x2D1E, 0x10BE}, {0x2D1F, 0x10BF}, {0x2D20, 0x10C0}, {0x2D21, 0x10C1}, {0x2D22, 0x10C2},
    {0x2D23, 0x10C3}, {0x2D24, 0x10C4}, {0x2D25, 0x10C5}, {0x2D27, 0x10C7}, {0x2D2D, 0x10CD},
    {0xA641, 0xA640}, {0xA643, 0xA642}, {0xA645, 0xA644}, {0xA647, 0xA646}, {0xA649, 0xA648},
    {0xA64B, 0xA64A}, {0xA64D, 0xA64C}, {0xA64F, 0xA64E}, {0xA651, 0xA650}, {0xA653, 0xA652},
    {0xA655, 0xA654}, {0xA657, 0xA656}, {0xA659, 0xA658}, {0xA65B, 0xA65A}, {0xA65D, 0xA65C},
    {0xA65F, 0xA65E}, {0xA661, 0xA660}, {0xA663, 0xA662}, {0xA665, 0xA664}, {0xA667, 0xA666},
    {0xA669, 0xA668}, {0xA66B, 0xA66A}, {0xA66D, 0xA66C}, {0xA681, 0xA680}, {0xA683, 0xA682},
    {0xA685, 0xA684}, {0xA687, 0xA686}, {0xA689, 0xA688}, {0xA68B, 0xA68A}, {0xA68D, 0xA68C},
    {0xA68F, 0xA68E}, {0xA691, 0xA690}, {0xA693, 0xA692}, {0xA695, 0xA694}, {0xA697, 0xA696},
    {0xA699, 0xA698}, {0xA69B, 0xA69A}, {0xA723, 0xA722}, {0xA725, 0xA724}, {0xA727, 0xA726},
    {0xA729, 0xA728}, {0xA72B, 0xA72A}, {0xA72D, 0xA72C}, {0xA72F, 0xA72E}, {0xA733, 0xA732},
    {0xA735, 0xA734}, {0xA737, 0xA736}, {0xA739, 0xA738}, {0xA73B, 0xA73A}, {0xA73D, 0xA73C},
    {0xA73F, 0xA73E}, {0xA741, 0xA740}, {0xA743, 0xA742}, {0xA745, 0xA744}, {0xA747, 0xA746},
    {0xA749, 0xA748}, {0xA74B, 0xA74A}, {0xA74D, 0xA74C}, {0xA74F, 0xA74E}, {0xA751, 0xA750},
    {0xA753, 0xA752}, {0xA755, 0xA754}, {0xA757, 0xA756}, {0xA759, 0xA758}, {0xA75B, 0xA75A},
    {0xA75D, 0xA75C}, {0xA75F, 0xA75E}, {0xA761, 0xA760}, {0xA763, 0xA762}, {0xA765, 0xA764},
    {0xA767, 0xA766}, {0xA769, 0xA768}, {0xA76B, 0xA76A}, {0xA76D, 0xA76C}, {0xA76F, 0xA76E},
    {0xA77A, 0xA779}, {0xA77C, 0xA77B}, {0xA77F, 0xA77E}, {0xA781, 0xA780}, {0xA783, 0xA782},
    {0xA785, 0xA784}, {0xA787, 0xA786}, {0xA78C, 0xA78B}, {0xA791, 0xA790}, {0xA793, 0xA792},
    {0xA794, 0xA7C4}, {0xA797, 0xA796}, {0xA799, 0xA798}, {0xA79B, 0xA79A}, {0xA79D, 0xA79C},
    {0xA79F, 0xA79E}, {0xA7A1, 0xA7A0}, {0xA7A3, 0xA7A2}, {0xA7A5, 0xA7A4}, {0xA7A7, 0xA7A6},
    {0xA7A9, 0xA7A8}, {0xA7B5, 0xA7B4}, {0xA7B7, 0xA7B6}, {0xA7B9, 0xA7B8}, {0xA7BB, 0xA7BA},
    {0xA7BD, 0xA7BC}, {0xA7BF, 0xA7BE}, {0xA7C1, 0xA7C0}, {0xA7C3, 0xA7C2}, {0xA7C8, 0xA7C7},
    {0xA7CA, 0xA7C9}, {0xA7D1, 0xA7D0}, {0xA7D7, 0xA7D6}, {0xA7D9, 0xA7D8}, {0xA7F6, 0xA7F5},
    {0xAB53, 0xA7B3}, {0xAB70, 0x13A0}, {0xAB71, 0x13A1}, {0xAB72, 0x13A2}, {0xAB73, 0x13A3},
    {0xAB74, 0x13A4}, {0xAB75, 0x13A5}, {0xAB76, 0x13A6}, {0xAB77, 0x13A7}, {0xAB78, 0x13A8},
    {0xAB79, 0x13A9}, {0xAB7A, 0x13AA}, {0xAB7B, 0x13AB}, {0xAB7C, 0x13AC}, {0xAB7D, 0x13AD},
    {0xAB7E, 0x13AE}, {0xAB7F, 0x13AF}, {0xAB80, 0x13B0}, {0xAB81, 0x13B1}, {0xAB82, 0x13B2},
    {0xAB83, 0x13B3}, {0xAB84, 0x13B4}, {0xAB85, 0x13B5}, {0xAB86, 0x13B6}, {0xAB87, 0x13B7},
    {0xAB88, 0x13B8}, {0xAB89, 0x13B9}, {0xAB8A, 0x13BA}, {0xAB8B, 0x13BB}, {0xAB8C, 0x13BC},
    {0xAB8D, 0x13BD}, {0xAB8E, 0x13BE}, {0xAB8F, 0x13BF}, {0xAB90, 0x13C0}, {0xAB91, 0x13C1},
    {0xAB92, 0x13C2}, {0xAB93, 0x13C3}, {0xAB94, 0x13C4}, {0xAB95, 0x13C5}, {0xAB96, 0x13C6},
    {0xAB97, 0x13C7}, {0xAB98, 0x13C8}, {0xAB99, 0x13C9}, {0xAB9A, 0x13CA}, {0xAB9B, 0x13CB},
    {0xAB9C, 0x13CC}, {0xAB9D, 0x13CD}, {0xAB9E, 0x13CE}, {0xAB9F, 0x13CF}, {0xABA0, 0x13D0},
    {0xABA1, 0x13D1}, {0xABA2, 0x13D2}, {0xABA3, 0x13D3}, {0xABA4, 0x13D4}, {0xABA5, 0x13D5},
    {0xABA6, 0x13D6}, {0xABA7, 0x13D7}, {0xABA8, 0x13D8}, {0xABA9, 0x13D9}, {0xABAA, 0x13DA},
    {0xABAB, 0x13DB}, {0xABAC, 0x13DC}, {0xABAD, 0x13DD}, {0xABAE, 0x13DE}, {0xABAF, 0x13DF},
    {0xABB0, 0x13E0}, {0xABB1, 0x13E1}, {0xABB2, 0x13E2}, {0xABB3, 0x13E3}, {0xABB4, 0x13E4},
    {0xABB5, 0x13E5}, {0xABB6, 0x13E6}, {0xABB7, 0x13E7}, {0xABB8, 0x13E8}, {0xABB9, 0x13E9},
    {0xABBA, 0x13EA}, {0xABBB, 0x13EB}, {0xABBC, 0x13EC}, {0xABBD, 0x13ED}, {0xABBE, 0x13EE},
    {0xABBF, 0x13EF}, {0xFF41, 0xFF21}, {0xFF42, 0xFF22}, {0xFF43, 0xFF23}, {0xFF44, 0xFF24},
    {0xFF45, 0xFF25}, {0xFF46, 0xFF26}, {0xFF47, 0xFF27}, {0xFF48, 0xFF28}, {0xFF49, 0xFF29},
    {0xFF4A, 0xFF2A}, {0xFF4B, 0xFF2B}, {0xFF4C, 0xFF2C}, {0xFF4D, 0xFF2D}, {0xFF4E, 0xFF2E},
    {0xFF4F, 0xFF2F}, {0xFF50, 0xFF30}, {0xFF51, 0xFF31}, {0xFF52, 0xFF32}, {0xFF53, 0xFF33},
    {0xFF54, 0xFF34}, {0xFF55, 0xFF35}, {0xFF56, 0xFF36}, {0xFF57, 0xFF37}, {0xFF58, 0xFF38},
    {0xFF59, 0xFF39}, {0xFF5A, 0xFF3A}, {0x10428, 0x10400}, {0x10429, 0x10401}, {0x1042A, 0x10402},
    {0x1042B, 0x10403}, {0x1042C, 0x10404}, {0x1042D, 0x10405}, {0x1042E, 0x10406},
    {0x1042F, 0x10407}, {0x10430, 0x10408}, {0x10431, 0x10409}, {0x10432, 0x1040A},
    {0x10433, 0x1040B}, {0x10434, 0x1040C}, {0x10435, 0x1040D}, {0x10436, 0x1040E},
    {0x10437, 0x1040F}, {0x10438, 0x10410}, {0x10439, 0x10411}, {0x1043A, 0x10412},
    {0x1043B, 0x10413}, {0x1043C, 0x10414}, {0x1043D, 0x10415}, {0x1043E, 0x10416},
    {0x1043F, 0x10417}, {0x10440, 0x10418}, {0x10441, 0x10419}, {0x10442, 0x1041A},
    {0x10443, 0x1041B}, {0x10444, 0x1041C}, {0x10445, 0x1041D}, {0x10446, 0x1041E},
    {0x10447, 0x1041F}, {0x10448, 0x10420}, {0x10449, 0x10421}, {0x1044A, 0x10422},
    {0x1044B, 0x10423}, {0x1044C, 0x10424}, {0x1044D, 0x10425}, {0x1044E, 0x10426},
    {0x1044F, 0x10427}, {0x104D8, 0x104B0}, {0x104D9, 0x104B1}, {0x104DA, 0x104B2},
    {0x104DB, 0x104B3}, {0x104DC, 0x104B4}, {0x104DD, 0x104B5}, {0x104DE, 0x104B6},
    {0x104DF, 0x104B7}, {0x104E0, 0x104B8}, {0x104E1, 0x104B9}, {0x104E2, 0x104BA},
    {0x104E3, 0x104BB}, {0x104E4, 0x104BC}, {0x104E5, 0x104BD}, {0x104E6, 0x104BE},
    {0x104E7, 0x104BF}, {0x104E8, 0x104C0}, {0x104E9, 0x104C1}, {0x104EA, 0x104C2},
    {0x104EB, 0x104C3}, {0x104EC, 0x104C4}, {0x104ED, 0x104C5}, {0x104EE, 0x104C6},
    {0x104EF, 0x104C7}, {0x104F0, 0x104C8}, {0x104F1, 0x104C9}, {0x104F2, 0x104CA},
    {0x104F3, 0x104CB}, {0x104F4, 0x104CC}, {0x104F5, 0x104CD}, {0x104F6, 0x104CE},
    {0x104F7, 0x104CF}, {0x104F8, 0x104D0}, {0x104F9, 0x104D1}, {0x104FA, 0x104D2},
    {0x104FB, 0x104D3}, {0x10597, 0x10570}, {0x10598, 0x10571}, {0x10599, 0x10572},
    {0x1059A, 0x10573}, {0x1059B, 0x10574}, {0x1059C, 0x10575}, {0x1059D, 0x10576},
    {0x1059E, 0x10577}, {0x1059F, 0x10578}, {0x105A0, 0x10579}, {0x105A1, 0x1057A},
    {0x105A3, 0x1057C}, {0x105A4, 0x1057D}, {0x105A5, 0x1057E}, {0x105A6, 0x1057F},
    {0x105A7, 0x10580}, {0x105A8, 0x10581}, {0x105A9, 0x10582}, {0x105AA, 0x10583},
    {0x105AB, 0x10584}, {0x105AC, 0x10585}, {0x105AD, 0x10586}, {0x105AE, 0x10587},
    {0x105AF, 0x10588}, {0x105B0, 0x10589}, {0x105B1, 0x1058A}, {0x105B3, 0x1058C},
    {0x105B4, 0x1058D}, {0x105B5, 0x1058E}, {0x105B6, 0x1058F}, {0x105B7, 0x10590},
    {0x105B8, 0x10591}, {0x105B9, 0x10592}, {0x105BB, 0x10594}, {0x105BC, 0x10595},
    {0x10CC0, 0x10C80}, {0x10CC1, 0x10C81}, {0x10CC2, 0x10C82}, {0x10CC3, 0x10C83},
    {0x10CC4, 0x10C84}, {0x10CC5, 0x10C85}, {0x10CC6, 0x10C86}, {0x10CC7, 0x10C87},
    {0x10CC8, 0x10C88}, {0x10CC9, 0x10C89}, {0x10CCA, 0x10C8A}, {0x10CCB, 0x10C8B},
    {0x10CCC, 0x10C8C}, {0x10CCD, 0x10C8D}, {0x10CCE, 0x10C8E}, {0x10CCF, 0x10C8F},
    {0x10CD0, 0x10C90}, {0x10CD1, 0x10C91}, {0x10CD2, 0x10C92}, {0x10CD3, 0x10C93},
    {0x10CD4, 0x10C94}, {0x10CD5, 0x10C95}, {0x10CD6, 0x10C96}, {0x10CD7, 0x10C97},
    {0x10CD8, 0x10C98}, {0x10CD9, 0x10C99}, {0x10CDA, 0x10C9A}, {0x10CDB, 0x10C9B},
    {0x10CDC, 0x10C9C}, {0x10CDD, 0x10C9D}, {0x10CDE, 0x10C9E}, {0x10CDF, 0x10C9F},
    {0x10CE0, 0x10CA0}, {0x10CE1, 0x10CA1}, {0x10CE2, 0x10CA2}, {0x10CE3, 0x10CA3},
    {0x10CE4, 0x10CA4}, {0x10CE5, 0x10CA5}, {0x10CE6, 0x10CA6}, {0x10CE7, 0x10CA7},
    {0x10CE8, 0x10CA8}, {0x10CE9, 0x10CA9}, {0x10CEA, 0x10CAA}, {0x10CEB, 0x10CAB},
    {0x10CEC, 0x10CAC}, {0x10CED, 0x10CAD}, {0x10CEE, 0x10CAE}, {0x10CEF, 0x10CAF},
    {0x10CF0, 0x10CB0}, {0x10CF1, 0x10CB1}, {0x10CF2, 0x10CB2}, {0x118C0, 0x118A0},
    {0x118C1, 0x118A1}, {0x118C2, 0x118A2}, {0x118C3, 0x118A3}, {0x118C4, 0x118A4},
    {0x118C5, 0x118A5}, {0x118C6, 0x118A6}, {0x118C7, 0x118A7}, {0x118C8, 0x118A8},
    {0x118C9, 0x118A9}, {0x118CA, 0x118AA}, {0x118CB, 0x118AB}, {0x118CC, 0x118AC},
    {0x118CD, 0x118AD}, {0x118CE, 0x118AE}, {0x118CF, 0x118AF}, {0x118D0, 0x118B0},
    {0x118D1, 0x118B1}, {0x118D2, 0x118B2}, {0x118D3, 0x118B3}, {0x118D4, 0x118B4},
    {0x118D5, 0x118B5}, {0x118D6, 0x118B6}, {0x118D7, 0x118B7}, {0x118D8, 0x118B8},
    {0x118D9, 0x118B9}, {0x118DA, 0x118BA}, {0x118DB, 0x118BB}, {0x118DC, 0x118BC},
    {0x118DD, 0x118BD}, {0x118DE, 0x118BE}, {0x118DF, 0x118BF}, {0x16E60, 0x16E40},
    {0x16E61, 0x16E41}, {0x16E62, 0x16E42}, {0x16E63, 0x16E43}, {0x16E64, 0x16E44},
    {0x16E65, 0x16E45}, {0x16E66, 0x16E46}, {0x16E67, 0x16E47}, {0x16E68, 0x16E48},
    {0x16E69, 0x16E49}, {0x16E6A, 0x16E4A}, {0x16E6B, 0x16E4B}, {0x16E6C, 0x16E4C},
    {0x16E6D, 0x16E4D}, {0x16E6E, 0x16E4E}, {0x16E6F, 0x16E4F}, {0x16E70, 0x16E50},
    {0x16E71, 0x16E51}, {0x16E72, 0x16E52}, {0x16E73, 0x16E53}, {0x16E74, 0x16E54},
    {0x16E75, 0x16E55}, {0x16E76, 0x16E56}, {0x16E77, 0x16E57}, {0x16E78, 0x16E58},
    {0x16E79, 0x16E59}, {0x16E7A, 0x16E5A}, {0x16E7B, 0x16E5B}, {0x16E7C, 0x16E5C},
    {0x16E7D, 0x16E5D}, {0x16E7E, 0x16E5E}, {0x16E7F, 0x16E5F}, {0x1E922, 0x1E900},
    {0x1E923, 0x1E901}, {0x1E924, 0x1E902}, {0x1E925, 0x1E903}, {0x1E926, 0x1E904},
    {0x1E927, 0x1E905}, {0x1E928, 0x1E906}, {0x1E929, 0x1E907}, {0x1E92A, 0x1E908},
    {0x1E92B, 0x1E909}, {0x1E92C, 0x1E90A}, {0x1E92D, 0x1E90B}, {0x1E92E, 0x1E90C},
    {0x1E92F, 0x1E90D}, {0x1E930, 0x1E90E}, {0x1E931, 0x1E90F}, {0x1E932, 0x1E910},
    {0x1E933, 0x1E911}, {0x1E934, 0x1E912}, {0x1E935, 0x1E913}, {0x1E936, 0x1E914},
    {0x1E937, 0x1E915}, {0x1E938, 0x1E916}, {0x1E939, 0x1E917}, {0x1E93A, 0x1E918},
    {0x1E93B, 0x1E919}, {0x1E93C, 0x1E91A}, {0x1E93D, 0x1E91B}, {0x1E93E, 0x1E91C},
    {0x1E93F, 0x1E91D}, {0x1E940, 0x1E91E}, {0x1E941, 0x1E91F}, {0x1E942, 0x1E920},
    {0x1E943, 0x1E921},
};
// lower(): 1433 code points, sorted by source
static const uint32_t CASE_LOWER[][2] = {
    {0x41, 0x61}, {0x42, 0x62}, {0x43, 0x63}, {0x44, 0x64}, {0x45, 0x65}, {0x46, 0x66},
    {0x47, 0x67}, {0x48, 0x68}, {0x49, 0x69}, {0x4A, 0x6A}, {0x4B, 0x6B}, {0x4C, 0x6C},
    {0x4D, 0x6D}, {0x4E, 0x6E}, {0x4F, 0x6F}, {0x50, 0x70}, {0x51, 0x71}, {0x52, 0x72},
    {0x53, 0x73}, {0x54, 0x74}, {0x55, 0x75}, {0x56, 0x76}, {0x57, 0x77}, {0x58, 0x78},
    {0x59, 0x79}, {0x5A, 0x7A}, {0xC0, 0xE0}, {0xC1, 0xE1}, {0xC2, 0xE2}, {0xC3, 0xE3},
    {0xC4, 0xE4}, {0xC5, 0xE5}, {0xC6, 0xE6}, {0xC7, 0xE7}, {0xC8, 0xE8}, {0xC9, 0xE9},
    {0xCA, 0xEA}, {0xCB, 0xEB}, {0xCC, 0xEC}, {0xCD, 0xED}, {0xCE, 0xEE}, {0xCF, 0xEF},
    {0xD0, 0xF0}, {0xD1, 0xF1}, {0xD2, 0xF2}, {0xD3, 0xF3}, {0xD4, 0xF4}, {0xD5, 0xF5},
    {0xD6, 0xF6}, {0xD8, 0xF8}, {0xD9, 0xF9}, {0xDA, 0xFA}, {0xDB, 0xFB}, {0xDC, 0xFC},
    {0xDD, 0xFD}, {0xDE, 0xFE}, {0x100, 0x101}, {0x102, 0x103}, {0x104, 0x105}, {0x106, 0x107},
    {0x108, 0x109}, {0x10A, 0x10B}, {0x10C, 0x10D}, {0x10E, 0x10F}, {0x110, 0x111}, {0x112, 0x113},
    {0x114, 0x115}, {0x116, 0x117}, {0x118, 0x119}, {0x11A, 0x11B}, {0x11C, 0x11D}, {0x11E, 0x11F},
    {0x120, 0x121}, {0x122, 0x123}, {0x124, 0x125}, {0x126, 0x127}, {0x128, 0x129}, {0x12A, 0x12B},
    {0x12C, 0x12D}, {0x12E, 0x12F}, {0x130, 0x69}, {0x132, 0x133}, {0x134, 0x135}, {0x136, 0x137},
    {0x139, 0x13A}, {0x13B, 0x13C}, {0x13D, 0x13E}, {0x13F, 0x140}, {0x141, 0x142}, {0x143, 0x144},
    {0x145, 0x146}, {0x147, 0x148}, {0x14A, 0x14B}, {0x14C, 0x14D}, {0x14E, 0x14F}, {0x150, 0x151},
    {0x152, 0x153}, {0x154, 0x155}, {0x156, 0x157}, {0x158, 0x159}, {0x15A, 0x15B}, {0x15C, 0x15D},
    {0x15E, 0x15F}, {0x160, 0x161}, {0x162, 0x163}, {0x164, 0x165}, {0x166, 0x167}, {0x168, 0x169},
    {0x16A, 0x16B}, {0x16C, 0x16D}, {0x16E, 0x16F}, {0x170, 0x171}, {0x172, 0x173}, {0x174, 0x175},
    {0x176, 0x177}, {0x178, 0xFF}, {0x179, 0x17A}, {0x17B, 0x17C}, {0x17D, 0x17E}, {0x181, 0x253},
    {0x182, 0x183}, {0x184, 0x185}, {0x186, 0x254}, {0x187, 0x188}, {0x189, 0x256}, {0x18A, 0x257},
    {0x18B, 0x18C}, {0x18E, 0x1DD}, {0x18F, 0x259}, {0x190, 0x25B}, {0x191, 0x192}, {0x193, 0x260},
    {0x194, 0x263}, {0x196, 0x269}, {0x197, 0x268}, {0x198, 0x199}, {0x19C, 0x26F}, {0x19D, 0x272},
    {0x19F, 0x275}, {0x1A0, 0x1A1}, {0x1A2, 0x1A3}, {0x1A4, 0x1A5}, {0x1A6, 0x280}, {0x1A7, 0x1A8},
    {0x1A9, 0x283}, {0x1AC, 0x1AD}, {0x1AE, 0x288}, {0x1AF, 0x1B0}, {0x1B1, 0x28A}, {0x1B2, 0x28B},
    {0x1B3, 0x1B4}, {0x1B5, 0x1B6}, {0x1B7, 0x292}, {0x1B8, 0x1B9}, {0x1BC, 0x1BD}, {0x1C4, 0x1C6},
    {0x1C5, 0x1C6}, {0x1C7, 0x1C9}, {0x1C8, 0x1C9}, {0x1CA, 0x1CC}, {0x1CB, 0x1CC}, {0x1CD, 0x1CE},
    {0x1CF, 0x1D0}, {0x1D1, 0x1D2}, {0x1D3, 0x1D4}, {0x1D5, 0x1D6}, {0x1D7, 0x1D8}, {0x1D9, 0x1DA},
    {0x1DB, 0x1DC}, {0x1DE, 0x1DF}, {0x1E0, 0x1E1}, {0x1E2, 0x1E3}, {0x1E4, 0x1E5}, {0x1E6, 0x1E7},
    {0x1E8, 0x1E9}, {0x1EA, 0x1EB}, {0x1EC, 0x1ED}, {0x1EE, 0x1EF}, {0x1F1, 0x1F3}, {0x1F2, 0x1F3},
    {0x1F4, 0x1F5}, {0x1F6, 0x195}, {0x1F7, 0x1BF}, {0x1F8, 0x1F9}, {0x1FA, 0x1FB}, {0x1FC, 0x1FD},
    {0x1FE, 0x1FF}, {0x200, 0x201}, {0x202, 0x203}, {0x204, 0x205}, {0x206, 0x207}, {0x208, 0x209},
    {0x20A, 0x20B}, {0x20C, 0x20D}, {0x20E, 0x20F}, {0x210, 0x211}, {0x212, 0x213}, {0x214, 0x215},
    {0x216, 0x217}, {0x218, 0x219}, {0x21A, 0x21B}, {0x21C, 0x21D}, {0x21E, 0x21F}, {0x220, 0x19E},
    {0x222, 0x223}, {0x224, 0x225}, {0x226, 0x227}, {0x228, 0x229}, {0x22A, 0x22B}, {0x22C, 0x22D},
    {0x22E, 0x22F}, {0x230, 0x231}, {0x232, 0x233}, {0x23A, 0x2C65}, {0x23B, 0x23C},
    {0x23D, 0x19A}, {0x23E, 0x2C66}, {0x241, 0x242}, {0x243, 0x180}, {0x244, 0x289},
    {0x245, 0x28C}, {0x246, 0x247}, {0x248, 0x249}, {0x24A, 0x24B}, {0x24C, 0x24D}, {0x24E, 0x24F},
    {0x370, 0x371}, {0x372, 0x373}, {0x376, 0x377}, {0x37F, 0x3F3}, {0x386, 0x3AC}, {0x388, 0x3AD},
    {0x389, 0x3AE}, {0x38A, 0x3AF}, {0x38C, 0x3CC}, {0x38E, 0x3CD}, {0x38F, 0x3CE}, {0x391, 0x3B1},
    {0x392, 0x3B2}, {0x393, 0x3B3}, {0x394, 0x3B4}, {0x395, 0x3B5}, {0x396, 0x3B6}, {0x397, 0x3B7},
    {0x398, 0x3B8}, {0x399, 0x3B9}, {0x39A, 0x3BA}, {0x39B, 0x3BB}, {0x39C, 0x3BC}, {0x39D, 0x3BD},
    {0x39E, 0x3BE}, {0x39F, 0x3BF}, {0x3A0, 0x3C0}, {0x3A1, 0x3C1}, {0x3A3, 0x3C3}, {0x3A4, 0x3C4},
    {0x3A5, 0x3C5}, {0x3A6, 0x3C6}, {0x3A7, 0x3C7}, {0x3A8, 0x3C8}, {0x3A9, 0x3C9}, {0x3AA, 0x3CA},
    {0x3AB, 0x3CB}, {0x3CF, 0x3D7}, {0x3D8, 0x3D9}, {0x3DA, 0x3DB}, {0x3DC, 0x3DD}, {0x3DE, 0x3DF},
    {0x3E0, 0x3E1}, {0x3E2, 0x3E3}, {0x3E4, 0x3E5}, {0x3E6, 0x3E7}, {0x3E8, 0x3E9}, {0x3EA, 0x3EB},
    {0x3EC, 0x3ED}, {0x3EE, 0x3EF}, {0x3F4, 0x3B8}, {0x3F7, 0x3F8}, {0x3F9, 0x3F2}, {0x3FA, 0x3FB},
    {0x3FD, 0x37B}, {0x3FE, 0x37C}, {0x3FF, 0x37D}, {0x400, 0x450}, {0x401, 0x451}, {0x402, 0x452},
    {0x403, 0x453}, {0x404, 0x454}, {0x405, 0x455}, {0x406, 0x456}, {0x407, 0x457}, {0x408, 0x458},
    {0x409, 0x459}, {0x40A, 0x45A}, {0x40B, 0x45B}, {0x40C, 0x45C}, {0x40D, 0x45D}, {0x40E, 0x45E},
    {0x40F, 0x45F}, {0x410, 0x430}, {0x411, 0x431}, {0x412, 0x432}, {0x413, 0x433}, {0x414, 0x434},
    {0x415, 0x435}, {0x416, 0x436}, {0x417, 0x437}, {0x418, 0x438}, {0x419, 0x439}, {0x41A, 0x43A},
    {0x41B, 0x43B}, {0x41C, 0x43C}, {0x41D, 0x43D}, {0x41E, 0x43E}, {0x41F, 0x43F}, {0x420, 0x440},
    {0x421, 0x441}, {0x422, 0x442}, {0x423, 0x443}, {0x424, 0x444}, {0x425, 0x445}, {0x426, 0x446},
    {0x427, 0x447}, {0x428, 0x448}, {0x429, 0x449}, {0x42A, 0x44A}, {0x42B, 0x44B}, {0x42C, 0x44C},
    {0x42D, 0x44D}, {0x42E, 0x44E}, {0x42F, 0x44F}, {0x460, 0x461}, {0x462, 0x463}, {0x464, 0x465},
    {0x466, 0x467}, {0x468, 0x469}, {0x46A, 0x46B}, {0x46C, 0x46D}, {0x46E, 0x46F}, {0x470, 0x471},
    {0x472, 0x473}, {0x474, 0x475}, {0x476, 0x477}, {0x478, 0x479}, {0x47A, 0x47B}, {0x47C, 0x47D},
    {0x47E, 0x47F}, {0x480, 0x481}, {0x48A, 0x48B}, {0x48C, 0x48D}, {0x48E, 0x48F}, {0x490, 0x491},
    {0x492, 0x493}, {0x494, 0x495}, {0x496, 0x497}, {0x498, 0x499}, {0x49A, 0x49B}, {0x49C, 0x49D},
    {0x49E, 0x49F}, {0x4A0, 0x4A1}, {0x4A2, 0x4A3}, {0x4A4, 0x4A5}, {0x4A6, 0x4A7}, {0x4A8, 0x4A9},
    {0x4AA, 0x4AB}, {0x4AC, 0x4AD}, {0x4AE, 0x4AF}, {0x4B0, 0x4B1}, {0x4B2, 0x4B3}, {0x4B4, 0x4B5},
    {0x4B6, 0x4B7}, {0x4B8, 0x4B9}, {0x4BA, 0x4BB}, {0x4BC, 0x4BD}, {0x4BE, 0x4BF}, {0x4C0, 0x4CF},
    {0x4C1, 0x4C2}, {0x4C3, 0x4C4}, {0x4C5, 0x4C6}, {0x4C7, 0x4C8}, {0x4C9, 0x4CA}, {0x4CB, 0x4CC},
    {0x4CD, 0x4CE}, {0x4D0, 0x4D1}, {0x4D2, 0x4D3}, {0x4D4, 0x4D5}, {0x4D6, 0x4D7}, {0x4D8, 0x4D9},
    {0x4DA, 0x4DB}, {0x4DC, 0x4DD}, {0x4DE, 0x4DF}, {0x4E0, 0x4E1}, {0x4E2, 0x4E3}, {0x4E4, 0x4E5},
    {0x4E6, 0x4E7}, {0x4E8, 0x4E9}, {0x4EA, 0x4EB}, {0x4EC, 0x4ED}, {0x4EE, 0x4EF}, {0x4F0, 0x4F1},
    {0x4F2, 0x4F3}, {0x4F4, 0x4F5}, {0x4F6, 0x4F7}, {0x4F8, 0x4F9}, {0x4FA, 0x4FB}, {0x4FC, 0x4FD},
    {0x4FE, 0x4FF}, {0x500, 0x501}, {0x502, 0x503}, {0x504, 0x505}, {0x506, 0x507}, {0x508, 0x509},
    {0x50A, 0x50B}, {0x50C, 0x50D}, {0x50E, 0x50F}, {0x510, 0x511}, {0x512, 0x513}, {0x514, 0x515},
    {0x516, 0x517}, {0x518, 0x519}, {0x51A, 0x51B}, {0x51C, 0x51D}, {0x51E, 0x51F}, {0x520, 0x521},
    {0x522, 0x523}, {0x524, 0x525}, {0x526, 0x527}, {0x528, 0x529}, {0x52A, 0x52B}, {0x52C, 0x52D},
    {0x52E, 0x52F}, {0x531, 0x561}, {0x532, 0x562}, {0x533, 0x563}, {0x534, 0x564}, {0x535, 0x565},
    {0x536, 0x566}, {0x537, 0x567}, {0x538, 0x568}, {0x539, 0x569}, {0x53A, 0x56A}, {0x53B, 0x56B},
    {0x53C, 0x56C}, {0x53D, 0x56D}, {0x53E, 0x56E}, {0x53F, 0x56F}, {0x540, 0x570}, {0x541, 0x571},
    {0x542, 0x572}, {0x543, 0x573}, {0x544, 0x574}, {0x545, 0x575}, {0x546, 0x576}, {0x547, 0x577},
    {0x548, 0x578}, {0x549, 0x579}, {0x54A, 0x57A}, {0x54B, 0x57B}, {0x54C, 0x57C}, {0x54D, 0x57D},
    {0x54E, 0x57E}, {0x54F, 0x57F}, {0x550, 0x580}, {0x551, 0x581}, {0x552, 0x582}, {0x553, 0x583},
    {0x554, 0x584}, {0x555, 0x585}, {0x556, 0x586}, {0x10A0, 0x2D00}, {0x10A1, 0x2D01},
    {0x10A2, 0x2D02}, {0x10A3, 0x2D03}, {0x10A4, 0x2D04}, {0x10A5, 0x2D05}, {0x10A6, 0x2D06},
    {0x10A7, 0x2D07}, {0x10A8, 0x2D08}, {0x10A9, 0x2D09}, {0x10AA, 0x2D0A}, {0x10AB, 0x2D0B},
    {0x10AC, 0x2D0C}, {0x10AD, 0x2D0D}, {0x10AE, 0x2D0E}, {0x10AF, 0x2D0F}, {0x10B0, 0x2D10},
    {0x10B1, 0x2D11}, {0x10B2, 0x2D12}, {0x10B3, 0x2D13}, {0x10B4, 0x2D14}, {0x10B5, 0x2D15},
    {0x10B6, 0x2D16}, {0x10B7, 0x2D17}, {0x10B8, 0x2D18}, {0x10B9, 0x2D19}, {0x10BA, 0x2D1A},
    {0x10BB, 0x2D1B}, {0x10BC, 0x2D1C}, {0x10BD, 0x2D1D}, {0x10BE, 0x2D1E}, {0x10BF, 0x2D1F},
    {0x10C0, 0x2D20}, {0x10C1, 0x2D21}, {0x10C2, 0x2D22}, {0x10C3, 0x2D23}, {0x10C4, 0x2D24},
    {0x10C5, 0x2D25}, {0x10C7, 0x2D27}, {0x10CD, 0x2D2D}, {0x13A0, 0xAB70}, {0x13A1, 0xAB71},
    {0x13A2, 0xAB72}, {0x13A3, 0xAB73}, {0x13A4, 0xAB74}, {0x13A5, 0xAB75}, {0x13A6, 0xAB76},
    {0x13A7, 0xAB77}, {0x13A8, 0xAB78}, {0x13A9, 0xAB79}, {0x13AA, 0xAB7A}, {0x13AB, 0xAB7B},
    {0x13AC, 0xAB7C}, {0x13AD, 0xAB7D}, {0x13AE, 0xAB7E}, {0x13AF, 0xAB7F}, {0x13B0, 0xAB80},
    {0x13B1, 0xAB81}, {0x13B2, 0xAB82}, {0x13B3, 0xAB83}, {0x13B4, 0xAB84}, {0x13B5, 0xAB85},
    {0x13B6, 0xAB86}, {0x13B7, 0xAB87}, {0x13B8, 0xAB88}, {0x13B9, 0xAB89}, {0x13BA, 0xAB8A},
    {0x13BB, 0xAB8B}, {0x13BC, 0xAB8C}, {0x13BD, 0xAB8D}, {0x13BE, 0xAB8E}, {0x13BF, 0xAB8F},
    {0x13C0, 0xAB90}, {0x13C1, 0xAB91}, {0x13C2, 0xAB92}, {0x13C3, 0xAB93}, {0x13C4, 0xAB94},
    {0x13C5, 0xAB95}, {0x13C6, 0xAB96}, {0x13C7, 0xAB97}, {0x13C8, 0xAB98}, {0x13C9, 0xAB99},
    {0x13CA, 0xAB9A}, {0x13CB, 0xAB9B}, {0x13CC, 0xAB9C}, {0x13CD, 0xAB9D}, {0x13CE, 0xAB9E},
    {0x13CF, 0xAB9F}, {0x13D0, 0xABA0}, {0x13D1, 0xABA1}, {0x13D2, 0xABA2}, {0x13D3, 0xABA3},
    {0x13D4, 0xABA4}, {0x13D5, 0xABA5}, {0x13D6, 0xABA6}, {0x13D7, 0xABA7}, {0x13D8, 0xABA8},
    {0x13D9, 0xABA9}, {0x13DA, 0xABAA}, {0x13DB, 0xABAB}, {0x13DC, 0xABAC}, {0x13DD, 0xABAD},
    {0x13DE, 0xABAE}, {0x13DF, 0xABAF}, {0x13E0, 0xABB0}, {0x13E1, 0xABB1}, {0x13E2, 0xABB2},
    {0x13E3, 0xABB3}, {0x13E4, 0xABB4}, {0x13E5, 0xABB5}, {0x13E6, 0xABB6}, {0x13E7, 0xABB7},
    {0x13E8, 0xABB8}, {0x13E9, 0xABB9}, {0x13EA, 0xABBA}, {0x13EB, 0xABBB}, {0x13EC, 0xABBC},
    {0x13ED, 0xABBD}, {0x13EE, 0xABBE}, {0x13EF, 0xABBF}, {0x13F0, 0x13F8}, {0x13F1, 0x13F9},
    {0x13F2, 0x13FA}, {0x13F3, 0x13FB}, {0x13F4, 0x13FC}, {0x13F5, 0x13FD}, {0x1C90, 0x10D0},
    {0x1C91, 0x10D1}, {0x1C92, 0x10D2}, {0x1C93, 0x10D3}, {0x1C94, 0x10D4}, {0x1C95, 0x10D5},
    {0x1C96, 0x10D6}, {0x1C97, 0x10D7}, {0x1C98, 0x10D8}, {0x1C99, 0x10D9}, {0x1C9A, 0x10DA},
    {0x1C9B, 0x10DB}, {0x1C9C, 0x10DC}, {0x1C9D, 0x10DD}, {0x1C9E, 0x10DE}, {0x1C9F, 0x10DF},
    {0x1CA0, 0x10E0}, {0x1CA1, 0x10E1}, {0x1CA2, 0x10E2}, {0x1CA3, 0x10E3}, {0x1CA4, 0x10E4},
    {0x1CA5, 0x10E5}, {0x1CA6, 0x10E6}, {0x1CA7, 0x10E7}, {0x1CA8, 0x10E8}, {0x1CA9, 0x10E9},
    {0x1CAA, 0x10EA}, {0x1CAB, 0x10EB}, {0x1CAC, 0x10EC}, {0x1CAD, 0x10ED}, {0x1CAE, 0x10EE},
    {0x1CAF, 0x10EF}, {0x1CB0, 0x10F0}, {0x1CB1, 0x10F1}, {0x1CB2, 0x10F2}, {0x1CB3, 0x10F3},
    {0x1CB4, 0x10F4}, {0x1CB5, 0x10F5}, {0x1CB6, 0x10F6}, {0x1CB7, 0x10F7}, {0x1CB8, 0x10F8},
    {0x1CB9, 0x10F9}, {0x1CBA, 0x10FA}, {0x1CBD, 0x10FD}, {0x1CBE, 0x10FE}, {0x1CBF, 0x10FF},
    {0x1E00, 0x1E01}, {0x1E02, 0x1E03}, {0x1E04, 0x1E05}, {0x1E06, 0x1E07}, {0x1E08, 0x1E09},
    {0x1E0A, 0x1E0B}, {0x1E0C, 0x1E0D}, {0x1E0E, 0x1E0F}, {0x1E10, 0x1E11}, {0x1E12, 0x1E13},
    {0x1E14, 0x1E15}, {0x1E16, 0x1E17}, {0x1E18, 0x1E19}, {0x1E1A, 0x1E1B}, {0x1E1C, 0x1E1D},
    {0x1E1E, 0x1E1F}, {0x1E20, 0x1E21}, {0x1E22, 0x1E23}, {0x1E24, 0x1E25}, {0x1E26, 0x1E27},
    {0x1E28, 0x1E29}, {0x1E2A, 0x1E2B}, {0x1E2C, 0x1E2D}, {0x1E2E, 0x1E2F}, {0x1E30, 0x1E31},
    {0x1E32, 0x1E33}, {0x1E34, 0x1E35}, {0x1E36, 0x1E37}, {0x1E38, 0x1E39}, {0x1E3A, 0x1E3B},
    {0x1E3C, 0x1E3D}, {0x1E3E, 0x1E3F}, {0x1E40, 0x1E41}, {0x1E42, 0x1E43}, {0x1E44, 0x1E45},
    {0x1E46, 0x1E47}, {0x1E48, 0x1E49}, {0x1E4A, 0x1E4B}, {0x1E4C, 0x1E4D}, {0x1E4E, 0x1E4F},
    {0x1E50, 0x1E51}, {0x1E52, 0x1E53}, {0x1E54, 0x1E55}, {0x1E56, 0x1E57}, {0x1E58, 0x1E59},
    {0x1E5A, 0x1E5B}, {0x1E5C, 0x1E5D}, {0x1E5E, 0x1E5F}, {0x1E60, 0x1E61}, {0x1E62, 0x1E63},
    {0x1E64, 0x1E65}, {0x1E66, 0x1E67}, {0x1E68, 0x1E69}, {0x1E6A, 0x1E6B}, {0x1E6C, 0x1E6D},
    {0x1E6E, 0x1E6F}, {0x1E70, 0x1E71}, {0x1E72, 0x1E73}, {0x1E74, 0x1E75}, {0x1E76, 0x1E77},
    {0x1E78, 0x1E79}, {0x1E7A, 0x1E7B}, {0x1E7C, 0x1E7D}, {0x1E7E, 0x1E7F}, {0x1E80, 0x1E81},
    {0x1E82, 0x1E83}, {0x1E84, 0x1E85}, {0x1E86, 0x1E87}, {0x1E88, 0x1E89}, {0x1E8A, 0x1E8B},
    {0x1E8C, 0x1E8D}, {0x1E8E, 0x1E8F}, {0x1E90, 0x1E91}, {0x1E92, 0x1E93}, {0x1E94, 0x1E95},
    {0x1E9E, 0xDF}, {0x1EA0, 0x1EA1}, {0x1EA2, 0x1EA3}, {0x1EA4, 0x1EA5}, {0x1EA6, 0x1EA7},
    {0x1EA8, 0x1EA9}, {0x1EAA, 0x1EAB}, {0x1EAC, 0x1EAD}, {0x1EAE, 0x1EAF}, {0x1EB0, 0x1EB1},
    {0x1EB2, 0x1EB3}, {0x1EB4, 0x1EB5}, {0x1EB6, 0x1EB7}, {0x1EB8, 0x1EB9}, {0x1EBA, 0x1EBB},
    {0x1EBC, 0x1EBD}, {0x1EBE, 0x1EBF}, {0x1EC0, 0x1EC1}, {0x1EC2, 0x1EC3}, {0x1EC4, 0x1EC5},
    {0x1EC6, 0x1EC7}, {0x1EC8, 0x1EC9}, {0x1ECA, 0x1ECB}, {0x1ECC, 0x1ECD}, {0x1ECE, 0x1ECF},
    {0x1ED0, 0x1ED1}, {0x1ED2, 0x1ED3}, {0x1ED4, 0x1ED5}, {0x1ED6, 0x1ED7}, {0x1ED8, 0x1ED9},
    {0x1EDA, 0x1EDB}, {0x1EDC, 0x1EDD}, {0x1EDE, 0x1EDF}, {0x1EE0, 0x1EE1}, {0x1EE2, 0x1EE3},
    {0x1EE4, 0x1EE5}, {0x1EE6, 0x1EE7}, {0x1EE8, 0x1EE9}, {0x1EEA, 0x1EEB}, {0x1EEC, 0x1EED},
    {0x1EEE, 0x1EEF}, {0x1EF0, 0x1EF1}, {0x1EF2, 0x1EF3}, {0x1EF4, 0x1EF5}, {0x1EF6, 0x1EF7},
    {0x1EF8, 0x1EF9}, {0x1EFA, 0x1EFB}, {0x1EFC, 0x1EFD}, {0x1EFE, 0x1EFF}, {0x1F08, 0x1F00},
    {0x1F09, 0x1F01}, {0x1F0A, 0x1F02}, {0x1F0B, 0x1F03}, {0x1F0C, 0x1F04}, {0x1F0D, 0x1F05},
    {0x1F0E, 0x1F06}, {0x1F0F, 0x1F07}, {0x1F18, 0x1F10}, {0x1F19, 0x1F11}, {0x1F1A, 0x1F12},
    {0x1F1B, 0x1F13}, {0x1F1C, 0x1F14}, {0x1F1D, 0x1F15}, {0x1F28, 0x1F20}, {0x1F29, 0x1F21},
    {0x1F2A, 0x1F22}, {0x1F2B, 0x1F23}, {0x1F2C, 0x1F24}, {0x1F2D, 0x1F25}, {0x1F2E, 0x1F26},
    {0x1F2F, 0x1F27}, {0x1F38, 0x1F30}, {0x1F39, 0x1F31}, {0x1F3A, 0x1F32}, {0x1F3B, 0x1F33},
    {0x1F3C, 0x1F34}, {0x1F3D, 0x1F35}, {0x1F3E, 0x1F36}, {0x1F3F, 0x1F37}, {0x1F48, 0x1F40},
    {0x1F49, 0x1F41}, {0x1F4A, 0x1F42}, {0x1F4B, 0x1F43}, {0x1F4C, 0x1F44}, {0x1F4D, 0x1F45},
    {0x1F59, 0x1F51}, {0x1F5B, 0x1F53}, {0x1F5D, 0x1F55}, {0x1F5F, 0x1F57}, {0x1F68, 0x1F60},
    {0x1F69, 0x1F61}, {0x1F6A, 0x1F62}, {0x1F6B, 0x1F63}, {0x1F6C, 0x1F64}, {0x1F6D, 0x1F65},
    {0x1F6E, 0x1F66}, {0x1F6F, 0x1F67}, {0x1F88, 0x1F80}, {0x1F89, 0x1F81}, {0x1F8A, 0x1F82},
    {0x1F8B, 0x1F83}, {0x1F8C, 0x1F84}, {0x1F8D, 0x1F85}, {0x1F8E, 0x1F86}, {0x1F8F, 0x1F87},
    {0x1F98, 0x1F90}, {0x1F99, 0x1F91}, {0x1F9A, 0x1F92}, {0x1F9B, 0x1F93}, {0x1F9C, 0x1F94},
    {0x1F9D, 0x1F95}, {0x1F9E, 0x1F96}, {0x1F9F, 0x1F97}, {0x1FA8, 0x1FA0}, {0x1FA9, 0x1FA1},
    {0x1FAA, 0x1FA2}, {0x1FAB, 0x1FA3}, {0x1FAC, 0x1FA4}, {0x1FAD, 0x1FA5}, {0x1FAE, 0x1FA6},
    {0x1FAF, 0x1FA7}, {0x1FB8, 0x1FB0}, {0x1FB9, 0x1FB1}, {0x1FBA, 0x1F70}, {0x1FBB, 0x1F71},
    {0x1FBC, 0x1FB3}, {0x1FC8, 0x1F72}, {0x1FC9, 0x1F73}, {0x1FCA, 0x1F74}, {0x1FCB, 0x1F75},
    {0x1FCC, 0x1FC3}, {0x1FD8, 0x1FD0}, {0x1FD9, 0x1FD1}, {0x1FDA, 0x1F76}, {0x1FDB, 0x1F77},
    {0x1FE8, 0x1FE0}, {0x1FE9, 0x1FE1}, {0x1FEA, 0x1F7A}, {0x1FEB, 0x1F7B}, {0x1FEC, 0x1FE5},
    {0x1FF8, 0x1F78}, {0x1FF9, 0x1F79}, {0x1FFA, 0x1F7C}, {0x1FFB, 0x1F7D}, {0x1FFC, 0x1FF3},
    {0x2126, 0x3C9}, {0x212A, 0x6B}, {0x212B, 0xE5}, {0x2132, 0x214E}, {0x2160, 0x2170},
    {0x2161, 0x2171}, {0x2162, 0x2172}, {0x2163, 0x2173}, {0x2164, 0x2174}, {0x2165, 0x2175},
    {0x2166, 0x2176}, {0x2167, 0x2177}, {0x2168, 0x2178}, {0x2169, 0x2179}, {0x216A, 0x217A},
    {0x216B, 0x217B}, {0x216C, 0x217C}, {0x216D, 0x217D}, {0x216E, 0x217E}, {0x216F, 0x217F},
    {0x2183, 0x2184}, {0x24B6, 0x24D0}, {0x24B7, 0x24D1}, {0x24B8, 0x24D2}, {0x24B9, 0x24D3},
    {0x24BA, 0x24D4}, {0x24BB, 0x24D5}, {0x24BC, 0x24D6}, {0x24BD, 0x24D7}, {0x24BE, 0x24D8},
    {0x24BF, 0x24D9}, {0x24C0, 0x24DA}, {0x24C1, 0x24DB}, {0x24C2, 0x24DC}, {0x24C3, 0x24DD},
    {0x24C4, 0x24DE}, {0x24C5, 0x24DF}, {0x24C6, 0x24E0}, {0x24C7, 0x24E1}, {0x24C8, 0x24E2},
    {0x24C9, 0x24E3}, {0x24CA, 0x24E4}, {0x24CB, 0x24E5}, {0x24CC, 0x24E6}, {0x24CD, 0x24E7},
    {0x24CE, 0x24E8}, {0x24CF, 0x24E9}, {0x2C00, 0x2C30}, {0x2C01, 0x2C31}, {0x2C02, 0x2C32},
    {0x2C03, 0x2C33}, {0x2C04, 0x2C34}, {0x2C05, 0x2C35}, {0x2C06, 0x2C36}, {0x2C07, 0x2C37},
    {0x2C08, 0x2C38}, {0x2C09, 0x2C39}, {0x2C0A, 0x2C3A}, {0x2C0B, 0x2C3B}, {0x2C0C, 0x2C3C},
    {0x2C0D, 0x2C3D}, {0x2C0E, 0x2C3E}, {0x2C0F, 0x2C3F}, {0x2C10, 0x2C40}, {0x2C11, 0x2C41},
    {0x2C12, 0x2C42}, {0x2C13, 0x2C43}, {0x2C14, 0x2C44}, {0x2C15, 0x2C45}, {0x2C16, 0x2C46},
    {0x2C17, 0x2C47}, {0x2C18, 0x2C48}, {0x2C19, 0x2C49}, {0x2C1A, 0x2C4A}, {0x2C1B, 0x2C4B},
    {0x2C1C, 0x2C4C}, {0x2C1D, 0x2C4D}, {0x2C1E, 0x2C4E}, {0x2C1F, 0x2C4F}, {0x2C20, 0x2C50},
    {0x2C21, 0x2C51}, {0x2C22, 0x2C52}, {0x2C23, 0x2C53}, {0x2C24, 0x2C54}, {0x2C25, 0x2C55},
    {0x2C26, 0x2C56}, {0x2C27, 0x2C57}, {0x2C28, 0x2C58}, {0x2C29, 0x2C59}, {0x2C2A, 0x2C5A},
    {0x2C2B, 0x2C5B}, {0x2C2C, 0x2C5C}, {0x2C2D, 0x2C5D}, {0x2C2E, 0x2C5E}, {0x2C2F, 0x2C5F},
    {0x2C60, 0x2C61}, {0x2C62, 0x26B}, {0x2C63, 0x1D7D}, {0x2C64, 0x27D}, {0x2C67, 0x2C68},
    {0x2C69, 0x2C6A}, {0x2C6B, 0x2C6C}, {0x2C6D, 0x251}, {0x2C6E, 0x271}, {0x2C6F, 0x250},
    {0x2C70, 0x252}, {0x2C72, 0x2C73}, {0x2C75, 0x2C76}, {0x2C7E, 0x23F}, {0x2C7F, 0x240},
    {0x2C80, 0x2C81}, {0x2C82, 0x2C83}, {0x2C84, 0x2C85}, {0x2C86, 0x2C87}, {0x2C88, 0x2C89},
    {0x2C8A, 0x2C8B}, {0x2C8C, 0x2C8D}, {0x2C8E, 0x2C8F}, {0x2C90, 0x2C91}, {0x2C92, 0x2C93},
    {0x2C94, 0x2C95}, {0x2C96, 0x2C97}, {0x2C98, 0x2C99}, {0x2C9A, 0x2C9B}, {0x2C9C, 0x2C9D},
    {0x2C9E, 0x2C9F}, {0x2CA0, 0x2CA1}, {0x2CA2, 0x2CA3}, {0x2CA4, 0x2CA5}, {0x2CA6, 0x2CA7},
    {0x2CA8, 0x2CA9}, {0x2CAA, 0x2CAB}, {0x2CAC, 0x2CAD}, {0x2CAE, 0x2CAF}, {0x2CB0, 0x2CB1},
    {0x2CB2, 0x2CB3}, {0x2CB4, 0x2CB5}, {0x2CB6, 0x2CB7}, {0x2CB8, 0x2CB9}, {0x2CBA, 0x2CBB},
    {0x2CBC, 0x2CBD}, {0x2CBE, 0x2CBF}, {0x2CC0, 0x2CC1}, {0x2CC2, 0x2CC3}, {0x2CC4, 0x2CC5},
    {0x2CC6, 0x2CC7}, {0x2CC8, 0x2CC9}, {0x2CCA, 0x2CCB}, {0x2CCC, 0x2CCD}, {0x2CCE, 0x2CCF},
    {0x2CD0, 0x2CD1}, {0x2CD2, 0x2CD3}, {0x2CD4, 0x2CD5}, {0x2CD6, 0x2CD7}, {0x2CD8, 0x2CD9},
    {0x2CDA, 0x2CDB}, {0x2CDC, 0x2CDD}, {0x2CDE, 0x2CDF}, {0x2CE0, 0x2CE1}, {0x2CE2, 0x2CE3},
    {0x2CEB, 0x2CEC}, {0x2CED, 0x2CEE}, {0x2CF2, 0x2CF3}, {0xA640, 0xA641}, {0xA642, 0xA643},
    {0xA644, 0xA645}, {0xA646, 0xA647}, {0xA648, 0xA649}, {0xA64A, 0xA64B}, {0xA64C, 0xA64D},
    {0xA64E, 0xA64F}, {0xA650, 0xA651}, {0xA652, 0xA653}, {0xA654, 0xA655}, {0xA656, 0xA657},
    {0xA658, 0xA659}, {0xA65A, 0xA65B}, {0xA65C, 0xA65D}, {0xA65E, 0xA65F}, {0xA660, 0xA661},
    {0xA662, 0xA663}, {0xA664, 0xA665}, {0xA666, 0xA667}, {0xA668, 0xA669}, {0xA66A, 0xA66B},
    {0xA66C, 0xA66D}, {0xA680, 0xA681}, {0xA682, 0xA683}, {0xA684, 0xA685}, {0xA686, 0xA687},
    {0xA688, 0xA689}, {0xA68A, 0xA68B}, {0xA68C, 0xA68D}, {0xA68E, 0xA68F}, {0xA690, 0xA691},
    {0xA692, 0xA693}, {0xA694, 0xA695}, {0xA696, 0xA697}, {0xA698, 0xA699}, {0xA69A, 0xA69B},
    {0xA722, 0xA723}, {0xA724, 0xA725}, {0xA726, 0xA727}, {0xA728, 0xA729}, {0xA72A, 0xA72B},
    {0xA72C, 0xA72D}, {0xA72E, 0xA72F}, {0xA732, 0xA733}, {0xA734, 0xA735}, {0xA736, 0xA737},
    {0xA738, 0xA739}, {0xA73A, 0xA73B}, {0xA73C, 0xA73D}, {0xA73E, 0xA73F}, {0xA740, 0xA741},
    {0xA742, 0xA743}, {0xA744, 0xA745}, {0xA746, 0xA747}, {0xA748, 0xA749}, {0xA74A, 0xA74B},
    {0xA74C, 0xA74D}, {0xA74E, 0xA74F}, {0xA750, 0xA751}, {0xA752, 0xA753}, {0xA754, 0xA755},
    {0xA756, 0xA757}, {0xA758, 0xA759}, {0xA75A, 0xA75B}, {0xA75C, 0xA75D}, {0xA75E, 0xA75F},
    {0xA760, 0xA761}, {0xA762, 0xA763}, {0xA764, 0xA765}, {0xA766, 0xA767}, {0xA768, 0xA769},
    {0xA76A, 0xA76B}, {0xA76C, 0xA76D}, {0xA76E, 0xA76F}, {0xA779, 0xA77A}, {0xA77B, 0xA77C},
    {0xA77D, 0x1D79}, {0xA77E, 0xA77F}, {0xA780, 0xA781}, {0xA782, 0xA783}, {0xA784, 0xA785},
    {0xA786, 0xA787}, {0xA78B, 0xA78C}, {0xA78D, 0x265}, {0xA790, 0xA791}, {0xA792, 0xA793},
    {0xA796, 0xA797}, {0xA798, 0xA799}, {0xA79A, 0xA79B}, {0xA79C, 0xA79D}, {0xA79E, 0xA79F},
    {0xA7A0, 0xA7A1}, {0xA7A2, 0xA7A3}, {0xA7A4, 0xA7A5}, {0xA7A6, 0xA7A7}, {0xA7A8, 0xA7A9},
    {0xA7AA, 0x266}, {0xA7AB, 0x25C}, {0xA7AC, 0x261}, {0xA7AD, 0x26C}, {0xA7AE, 0x26A},
    {0xA7B0, 0x29E}, {0xA7B1, 0x287}, {0xA7B2, 0x29D}, {0xA7B3, 0xAB53}, {0xA7B4, 0xA7B5},
    {0xA7B6, 0xA7B7}, {0xA7B8, 0xA7B9}, {0xA7BA, 0xA7BB}, {0xA7BC, 0xA7BD}, {0xA7BE, 0xA7BF},
    {0xA7C0, 0xA7C1}, {0xA7C2, 0xA7C3}, {0xA7C4, 0xA794}, {0xA7C5, 0x282}, {0xA7C6, 0x1D8E},
    {0xA7C7, 0xA7C8}, {0xA7C9, 0xA7CA}, {0xA7D0, 0xA7D1}, {0xA7D6, 0xA7D7}, {0xA7D8, 0xA7D9},
    {0xA7F5, 0xA7F6}, {0xFF21, 0xFF41}, {0xFF22, 0xFF42}, {0xFF23, 0xFF43}, {0xFF24, 0xFF44},
    {0xFF25, 0xFF45}, {0xFF26, 0xFF46}, {0xFF27, 0xFF47}, {0xFF28, 0xFF48}, {0xFF29, 0xFF49},
    {0xFF2A, 0xFF4A}, {0xFF2B, 0xFF4B}, {0xFF2C, 0xFF4C}, {0xFF2D, 0xFF4D}, {0xFF2E, 0xFF4E},
    {0xFF2F, 0xFF4F}, {0xFF30, 0xFF50}, {0xFF31, 0xFF51}, {0xFF32, 0xFF52}, {0xFF33, 0xFF53},
    {0xFF34, 0xFF54}, {0xFF35, 0xFF55}, {0xFF36, 0xFF56}, {0xFF37, 0xFF57}, {0xFF38, 0xFF58},
    {0xFF39, 0xFF59}, {0xFF3A, 0xFF5A}, {0x10400, 0x10428}, {0x10401, 0x10429}, {0x10402, 0x1042A},
    {0x10403, 0x1042B}, {0x10404, 0x1042C}, {0x10405, 0x1042D}, {0x10406, 0x1042E},
    {0x10407, 0x1042F}, {0x10408, 0x10430}, {0x10409, 0x10431}, {0x1040A, 0x10432},
    {0x1040B, 0x10433}, {0x1040C, 0x10434}, {0x1040D, 0x10435}, {0x1040E, 0x10436},
    {0x1040F, 0x10437}, {0x10410, 0x10438}, {0x10411, 0x10439}, {0x10412, 0x1043A},
    {0x10413, 0x1043B}, {0x10414, 0x1043C}, {0x10415, 0x1043D}, {0x10416, 0x1043E},
    {0x10417, 0x1043F}, {0x10418, 0x10440}, {0x10419, 0x10441}, {0x1041A, 0x10442},
    {0x1041B, 0x10443}, {0x1041C, 0x10444}, {0x1041D, 0x10445}, {0x1041E, 0x10446},
    {0x1041F, 0x10447}, {0x10420, 0x10448}, {0x10421, 0x10449}, {0x10422, 0x1044A},
    {0x10423, 0x1044B}, {0x10424, 0x1044C}, {0x10425, 0x1044D}, {0x10426, 0x1044E},
    {0x10427, 0x1044F}, {0x104B0, 0x104D8}, {0x104B1, 0x104D9}, {0x104B2, 0x104DA},
    {0x104B3, 0x104DB}, {0x104B4, 0x104DC}, {0x104B5, 0x104DD}, {0x104B6, 0x104DE},
    {0x104B7, 0x104DF}, {0x104B8, 0x104E0}, {0x104B9, 0x104E1}, {0x104BA, 0x104E2},
    {0x104BB, 0x104E3}, {0x104BC, 0x104E4}, {0x104BD, 0x104E5}, {0x104BE, 0x104E6},
    {0x104BF, 0x104E7}, {0x104C0, 0x104E8}, {0x104C1, 0x104E9}, {0x104C2, 0x104EA},
    {0x104C3, 0x104EB}, {0x104C4, 0x104EC}, {0x104C5, 0x104ED}, {0x104C6, 0x104EE},
    {0x104C7, 0x104EF}, {0x104C8, 0x104F0}, {0x104C9, 0x104F1}, {0x104CA, 0x104F2},
    {0x104CB, 0x104F3}, {0x104CC, 0x104F4}, {0x104CD, 0x104F5}, {0x104CE, 0x104F6},
    {0x104CF, 0x104F7}, {0x104D0, 0x104F8}, {0x104D1, 0x104F9}, {0x104D2, 0x104FA},
    {0x104D3, 0x104FB}, {0x10570, 0x10597}, {0x10571, 0x10598}, {0x10572, 0x10599},
    {0x10573, 0x1059A}, {0x10574, 0x1059B}, {0x10575, 0x1059C}, {0x10576, 0x1059D},
    {0x10577, 0x1059E}, {0x10578, 0x1059F}, {0x10579, 0x105A0}, {0x1057A, 0x105A1},
    {0x1057C, 0x105A3}, {0x1057D, 0x105A4}, {0x1057E, 0x105A5}, {0x1057F, 0x105A6},
    {0x10580, 0x105A7}, {0x10581, 0x105A8}, {0x10582, 0x105A9}, {0x10583, 0x105AA},
    {0x10584, 0x105AB}, {0x10585, 0x105AC}, {0x10586, 0x105AD}, {0x10587, 0x105AE},
    {0x10588, 0x105AF}, {0x10589, 0x105B0}, {0x1058A, 0x105B1}, {0x1058C, 0x105B3},
    {0x1058D, 0x105B4}, {0x1058E, 0x105B5}, {0x1058F, 0x105B6}, {0x10590, 0x105B7},
    {0x10591, 0x105B8}, {0x10592, 0x105B9}, {0x10594, 0x105BB}, {0x10595, 0x105BC},
    {0x10C80, 0x10CC0}, {0x10C81, 0x10CC1}, {0x10C82, 0x10CC2}, {0x10C83, 0x10CC3},
    {0x10C84, 0x10CC4}, {0x10C85, 0x10CC5}, {0x10C86, 0x10CC6}, {0x10C87, 0x10CC7},
    {0x10C88, 0x10CC8}, {0x10C89, 0x10CC9}, {0x10C8A, 0x10CCA}, {0x10C8B, 0x10CCB},
    {0x10C8C, 0x10CCC}, {0x10C8D, 0x10CCD}, {0x10C8E, 0x10CCE}, {0x10C8F, 0x10CCF},
    {0x10C90, 0x10CD0}, {0x10C91, 0x10CD1}, {0x10C92, 0x10CD2}, {0x10C93, 0x10CD3},
    {0x10C94, 0x10CD4}, {0x10C95, 0x10CD5}, {0x10C96, 0x10CD6}, {0x10C97, 0x10CD7},
    {0x10C98, 0x10CD8}, {0x10C99, 0x10CD9}, {0x10C9A, 0x10CDA}, {0x10C9B, 0x10CDB},
    {0x10C9C, 0x10CDC}, {0x10C9D, 0x10CDD}, {0x10C9E, 0x10CDE}, {0x10C9F, 0x10CDF},
    {0x10CA0, 0x10CE0}, {0x10CA1, 0x10CE1}, {0x10CA2, 0x10CE2}, {0x10CA3, 0x10CE3},
    {0x10CA4, 0x10CE4}, {0x10CA5, 0x10CE5}, {0x10CA6, 0x10CE6}, {0x10CA7, 0x10CE7},
    {0x10CA8, 0x10CE8}, {0x10CA9, 0x10CE9}, {0x10CAA, 0x10CEA}, {0x10CAB, 0x10CEB},
    {0x10CAC, 0x10CEC}, {0x10CAD, 0x10CED}, {0x10CAE, 0x10CEE}, {0x10CAF, 0x10CEF},
    {0x10CB0, 0x10CF0}, {0x10CB1, 0x10CF1}, {0x10CB2, 0x10CF2}, {0x118A0, 0x118C0},
    {0x118A1, 0x118C1}, {0x118A2, 0x118C2}, {0x118A3, 0x118C3}, {0x118A4, 0x118C4},
    {0x118A5, 0x118C5}, {0x118A6, 0x118C6}, {0x118A7, 0x118C7}, {0x118A8, 0x118C8},
    {0x118A9, 0x118C9}, {0x118AA, 0x118CA}, {0x118AB, 0x118CB}, {0x118AC, 0x118CC},
    {0x118AD, 0x118CD}, {0x118AE, 0x118CE}, {0x118AF, 0x118CF}, {0x118B0, 0x118D0},
    {0x118B1, 0x118D1}, {0x118B2, 0x118D2}, {0x118B3, 0x118D3}, {0x118B4, 0x118D4},
    {0x118B5, 0x118D5}, {0x118B6, 0x118D6}, {0x118B7, 0x118D7}, {0x118B8, 0x118D8},
    {0x118B9, 0x118D9}, {0x118BA, 0x118DA}, {0x118BB, 0x118DB}, {0x118BC, 0x118DC},
    {0x118BD, 0x118DD}, {0x118BE, 0x118DE}, {0x118BF, 0x118DF}, {0x16E40, 0x16E60},
    {0x16E41, 0x16E61}, {0x16E42, 0x16E62}, {0x16E43, 0x16E63}, {0x16E44, 0x16E64},
    {0x16E45, 0x16E65}, {0x16E46, 0x16E66}, {0x16E47, 0x16E67}, {0x16E48, 0x16E68},
    {0x16E49, 0x16E69}, {0x16E4A, 0x16E6A}, {0x16E4B, 0x16E6B}, {0x16E4C, 0x16E6C},
    {0x16E4D, 0x16E6D}, {0x16E4E, 0x16E6E}, {0x16E4F, 0x16E6F}, {0x16E50, 0x16E70},
    {0x16E51, 0x16E71}, {0x16E52, 0x16E72}, {0x16E53, 0x16E73}, {0x16E54, 0x16E74},
    {0x16E55, 0x16E75}, {0x16E56, 0x16E76}, {0x16E57, 0x16E77}, {0x16E58, 0x16E78},
    {0x16E59, 0x16E79}, {0x16E5A, 0x16E7A}, {0x16E5B, 0x16E7B}, {0x16E5C, 0x16E7C},
    {0x16E5D, 0x16E7D}, {0x16E5E, 0x16E7E}, {0x16E5F, 0x16E7F}, {0x1E900, 0x1E922},
    {0x1E901, 0x1E923}, {0x1E902, 0x1E924}, {0x1E903, 0x1E925}, {0x1E904, 0x1E926},
    {0x1E905, 0x1E927}, {0x1E906, 0x1E928}, {0x1E907, 0x1E929}, {0x1E908, 0x1E92A},
    {0x1E909, 0x1E92B}, {0x1E90A, 0x1E92C}, {0x1E90B, 0x1E92D}, {0x1E90C, 0x1E92E},
    {0x1E90D, 0x1E92F}, {0x1E90E, 0x1E930}, {0x1E90F, 0x1E931}, {0x1E910, 0x1E932},
    {0x1E911, 0x1E933}, {0x1E912, 0x1E934}, {0x1E913, 0x1E935}, {0x1E914, 0x1E936},
    {0x1E915, 0x1E937}, {0x1E916, 0x1E938}, {0x1E917, 0x1E939}, {0x1E918, 0x1E93A},
    {0x1E919, 0x1E93B}, {0x1E91A, 0x1E93C}, {0x1E91B, 0x1E93D}, {0x1E91C, 0x1E93E},
    {0x1E91D, 0x1E93F}, {0x1E91E, 0x1E940}, {0x1E91F, 0x1E941}, {0x1E920, 0x1E942},
    {0x1E921, 0x1E943},
};
// END CASE TABLES

std::string case_map(std::string_view s, bool upper) {
  std::string r;
  r.reserve(s.size());
  const auto* t = upper ? CASE_UPPER : CASE_LOWER;
  size_t n = upper ? sizeof CASE_UPPER / sizeof CASE_UPPER[0] : sizeof CASE_LOWER / sizeof CASE_LOWER[0];
  for (size_t i = 0; i < s.size();) {
    unsigned char c = (unsigned char)s[i];
    if (c < 0x80) {
      r.push_back(char(upper ? std::toupper(c) : std::tolower(c)));
      ++i;
      continue;
    }
    uint32_t cp = utf8_next(s, i);
    size_t lo = 0, hi = n;
    while (lo < hi) {
      size_t mid = (lo + hi) / 2;
      if (t[mid][0] < cp)
        lo = mid + 1;
      else
        hi = mid;
    }
    utf8_put(r, lo < n && t[lo][0] == cp ? t[lo][1] : cp);
  }
  return r;
}

// (code point, its base letter): letters whose canonical decomposition is
// a base letter plus combining marks (generated from Unicode data).
static const uint32_t ACCENTED[][2] = {
  {0xC0, 0x41}, {0xC1, 0x41}, {0xC2, 0x41}, {0xC3, 0x41}, {0xC4, 0x41}, {0xC5, 0x41},
  {0xC7, 0x43}, {0xC8, 0x45}, {0xC9, 0x45}, {0xCA, 0x45}, {0xCB, 0x45}, {0xCC, 0x49},
  {0xCD, 0x49}, {0xCE, 0x49}, {0xCF, 0x49}, {0xD1, 0x4E}, {0xD2, 0x4F}, {0xD3, 0x4F},
  {0xD4, 0x4F}, {0xD5, 0x4F}, {0xD6, 0x4F}, {0xD9, 0x55}, {0xDA, 0x55}, {0xDB, 0x55},
  {0xDC, 0x55}, {0xDD, 0x59}, {0xE0, 0x61}, {0xE1, 0x61}, {0xE2, 0x61}, {0xE3, 0x61},
  {0xE4, 0x61}, {0xE5, 0x61}, {0xE7, 0x63}, {0xE8, 0x65}, {0xE9, 0x65}, {0xEA, 0x65},
  {0xEB, 0x65}, {0xEC, 0x69}, {0xED, 0x69}, {0xEE, 0x69}, {0xEF, 0x69}, {0xF1, 0x6E},
  {0xF2, 0x6F}, {0xF3, 0x6F}, {0xF4, 0x6F}, {0xF5, 0x6F}, {0xF6, 0x6F}, {0xF9, 0x75},
  {0xFA, 0x75}, {0xFB, 0x75}, {0xFC, 0x75}, {0xFD, 0x79}, {0xFF, 0x79}, {0x100, 0x41},
  {0x101, 0x61}, {0x102, 0x41}, {0x103, 0x61}, {0x104, 0x41}, {0x105, 0x61}, {0x106, 0x43},
  {0x107, 0x63}, {0x108, 0x43}, {0x109, 0x63}, {0x10A, 0x43}, {0x10B, 0x63}, {0x10C, 0x43},
  {0x10D, 0x63}, {0x10E, 0x44}, {0x10F, 0x64}, {0x112, 0x45}, {0x113, 0x65}, {0x114, 0x45},
  {0x115, 0x65}, {0x116, 0x45}, {0x117, 0x65}, {0x118, 0x45}, {0x119, 0x65}, {0x11A, 0x45},
  {0x11B, 0x65}, {0x11C, 0x47}, {0x11D, 0x67}, {0x11E, 0x47}, {0x11F, 0x67}, {0x120, 0x47},
  {0x121, 0x67}, {0x122, 0x47}, {0x123, 0x67}, {0x124, 0x48}, {0x125, 0x68}, {0x128, 0x49},
  {0x129, 0x69}, {0x12A, 0x49}, {0x12B, 0x69}, {0x12C, 0x49}, {0x12D, 0x69}, {0x12E, 0x49},
  {0x12F, 0x69}, {0x130, 0x49}, {0x134, 0x4A}, {0x135, 0x6A}, {0x136, 0x4B}, {0x137, 0x6B},
  {0x139, 0x4C}, {0x13A, 0x6C}, {0x13B, 0x4C}, {0x13C, 0x6C}, {0x13D, 0x4C}, {0x13E, 0x6C},
  {0x143, 0x4E}, {0x144, 0x6E}, {0x145, 0x4E}, {0x146, 0x6E}, {0x147, 0x4E}, {0x148, 0x6E},
  {0x14C, 0x4F}, {0x14D, 0x6F}, {0x14E, 0x4F}, {0x14F, 0x6F}, {0x150, 0x4F}, {0x151, 0x6F},
  {0x154, 0x52}, {0x155, 0x72}, {0x156, 0x52}, {0x157, 0x72}, {0x158, 0x52}, {0x159, 0x72},
  {0x15A, 0x53}, {0x15B, 0x73}, {0x15C, 0x53}, {0x15D, 0x73}, {0x15E, 0x53}, {0x15F, 0x73},
  {0x160, 0x53}, {0x161, 0x73}, {0x162, 0x54}, {0x163, 0x74}, {0x164, 0x54}, {0x165, 0x74},
  {0x168, 0x55}, {0x169, 0x75}, {0x16A, 0x55}, {0x16B, 0x75}, {0x16C, 0x55}, {0x16D, 0x75},
  {0x16E, 0x55}, {0x16F, 0x75}, {0x170, 0x55}, {0x171, 0x75}, {0x172, 0x55}, {0x173, 0x75},
  {0x174, 0x57}, {0x175, 0x77}, {0x176, 0x59}, {0x177, 0x79}, {0x178, 0x59}, {0x179, 0x5A},
  {0x17A, 0x7A}, {0x17B, 0x5A}, {0x17C, 0x7A}, {0x17D, 0x5A}, {0x17E, 0x7A}, {0x1A0, 0x4F},
  {0x1A1, 0x6F}, {0x1AF, 0x55}, {0x1B0, 0x75}, {0x1CD, 0x41}, {0x1CE, 0x61}, {0x1CF, 0x49},
  {0x1D0, 0x69}, {0x1D1, 0x4F}, {0x1D2, 0x6F}, {0x1D3, 0x55}, {0x1D4, 0x75}, {0x1D5, 0x55},
  {0x1D6, 0x75}, {0x1D7, 0x55}, {0x1D8, 0x75}, {0x1D9, 0x55}, {0x1DA, 0x75}, {0x1DB, 0x55},
  {0x1DC, 0x75}, {0x1DE, 0x41}, {0x1DF, 0x61}, {0x1E0, 0x41}, {0x1E1, 0x61}, {0x1E2, 0xC6},
  {0x1E3, 0xE6}, {0x1E6, 0x47}, {0x1E7, 0x67}, {0x1E8, 0x4B}, {0x1E9, 0x6B}, {0x1EA, 0x4F},
  {0x1EB, 0x6F}, {0x1EC, 0x4F}, {0x1ED, 0x6F}, {0x1EE, 0x1B7}, {0x1EF, 0x292}, {0x1F0, 0x6A},
  {0x1F4, 0x47}, {0x1F5, 0x67}, {0x1F8, 0x4E}, {0x1F9, 0x6E}, {0x1FA, 0x41}, {0x1FB, 0x61},
  {0x1FC, 0xC6}, {0x1FD, 0xE6}, {0x1FE, 0xD8}, {0x1FF, 0xF8}, {0x200, 0x41}, {0x201, 0x61},
  {0x202, 0x41}, {0x203, 0x61}, {0x204, 0x45}, {0x205, 0x65}, {0x206, 0x45}, {0x207, 0x65},
  {0x208, 0x49}, {0x209, 0x69}, {0x20A, 0x49}, {0x20B, 0x69}, {0x20C, 0x4F}, {0x20D, 0x6F},
  {0x20E, 0x4F}, {0x20F, 0x6F}, {0x210, 0x52}, {0x211, 0x72}, {0x212, 0x52}, {0x213, 0x72},
  {0x214, 0x55}, {0x215, 0x75}, {0x216, 0x55}, {0x217, 0x75}, {0x218, 0x53}, {0x219, 0x73},
  {0x21A, 0x54}, {0x21B, 0x74}, {0x21E, 0x48}, {0x21F, 0x68}, {0x226, 0x41}, {0x227, 0x61},
  {0x228, 0x45}, {0x229, 0x65}, {0x22A, 0x4F}, {0x22B, 0x6F}, {0x22C, 0x4F}, {0x22D, 0x6F},
  {0x22E, 0x4F}, {0x22F, 0x6F}, {0x230, 0x4F}, {0x231, 0x6F}, {0x232, 0x59}, {0x233, 0x79},
  {0x374, 0x2B9}, {0x37E, 0x3B}, {0x385, 0xA8}, {0x386, 0x391}, {0x387, 0xB7}, {0x388, 0x395},
  {0x389, 0x397}, {0x38A, 0x399}, {0x38C, 0x39F}, {0x38E, 0x3A5}, {0x38F, 0x3A9}, {0x390, 0x3B9},
  {0x3AA, 0x399}, {0x3AB, 0x3A5}, {0x3AC, 0x3B1}, {0x3AD, 0x3B5}, {0x3AE, 0x3B7}, {0x3AF, 0x3B9},
  {0x3B0, 0x3C5}, {0x3CA, 0x3B9}, {0x3CB, 0x3C5}, {0x3CC, 0x3BF}, {0x3CD, 0x3C5}, {0x3CE, 0x3C9},
  {0x3D3, 0x3D2}, {0x3D4, 0x3D2}, {0x400, 0x415}, {0x401, 0x415}, {0x403, 0x413}, {0x407, 0x406},
  {0x40C, 0x41A}, {0x40D, 0x418}, {0x40E, 0x423}, {0x419, 0x418}, {0x439, 0x438}, {0x450, 0x435},
  {0x451, 0x435}, {0x453, 0x433}, {0x457, 0x456}, {0x45C, 0x43A}, {0x45D, 0x438}, {0x45E, 0x443},
  {0x476, 0x474}, {0x477, 0x475}, {0x4C1, 0x416}, {0x4C2, 0x436}, {0x4D0, 0x410}, {0x4D1, 0x430},
  {0x4D2, 0x410}, {0x4D3, 0x430}, {0x4D6, 0x415}, {0x4D7, 0x435}, {0x4DA, 0x4D8}, {0x4DB, 0x4D9},
  {0x4DC, 0x416}, {0x4DD, 0x436}, {0x4DE, 0x417}, {0x4DF, 0x437}, {0x4E2, 0x418}, {0x4E3, 0x438},
  {0x4E4, 0x418}, {0x4E5, 0x438}, {0x4E6, 0x41E}, {0x4E7, 0x43E}, {0x4EA, 0x4E8}, {0x4EB, 0x4E9},
  {0x4EC, 0x42D}, {0x4ED, 0x44D}, {0x4EE, 0x423}, {0x4EF, 0x443}, {0x4F0, 0x423}, {0x4F1, 0x443},
  {0x4F2, 0x423}, {0x4F3, 0x443}, {0x4F4, 0x427}, {0x4F5, 0x447}, {0x4F8, 0x42B}, {0x4F9, 0x44B},
  {0x622, 0x627}, {0x623, 0x627}, {0x624, 0x648}, {0x625, 0x627}, {0x626, 0x64A}, {0x6C0, 0x6D5},
  {0x6C2, 0x6C1}, {0x6D3, 0x6D2}, {0x929, 0x928}, {0x931, 0x930}, {0x934, 0x933}, {0x958, 0x915},
  {0x959, 0x916}, {0x95A, 0x917}, {0x95B, 0x91C}, {0x95C, 0x921}, {0x95D, 0x922}, {0x95E, 0x92B},
  {0x95F, 0x92F}, {0x9DC, 0x9A1}, {0x9DD, 0x9A2}, {0x9DF, 0x9AF}, {0xA33, 0xA32}, {0xA36, 0xA38},
  {0xA59, 0xA16}, {0xA5A, 0xA17}, {0xA5B, 0xA1C}, {0xA5E, 0xA2B}, {0xB48, 0xB47}, {0xB5C, 0xB21},
  {0xB5D, 0xB22}, {0xCC0, 0xCD5}, {0xCC7, 0xCD5}, {0xCC8, 0xCD6}, {0xCCA, 0xCC2}, {0xDDA, 0xDD9},
  {0xF43, 0xF42}, {0xF4D, 0xF4C}, {0xF52, 0xF51}, {0xF57, 0xF56}, {0xF5C, 0xF5B}, {0xF69, 0xF40},
  {0x1026, 0x1025}, {0x1B3B, 0x1B35}, {0x1B3D, 0x1B35}, {0x1B43, 0x1B35}, {0x1E00, 0x41}, {0x1E01, 0x61},
  {0x1E02, 0x42}, {0x1E03, 0x62}, {0x1E04, 0x42}, {0x1E05, 0x62}, {0x1E06, 0x42}, {0x1E07, 0x62},
  {0x1E08, 0x43}, {0x1E09, 0x63}, {0x1E0A, 0x44}, {0x1E0B, 0x64}, {0x1E0C, 0x44}, {0x1E0D, 0x64},
  {0x1E0E, 0x44}, {0x1E0F, 0x64}, {0x1E10, 0x44}, {0x1E11, 0x64}, {0x1E12, 0x44}, {0x1E13, 0x64},
  {0x1E14, 0x45}, {0x1E15, 0x65}, {0x1E16, 0x45}, {0x1E17, 0x65}, {0x1E18, 0x45}, {0x1E19, 0x65},
  {0x1E1A, 0x45}, {0x1E1B, 0x65}, {0x1E1C, 0x45}, {0x1E1D, 0x65}, {0x1E1E, 0x46}, {0x1E1F, 0x66},
  {0x1E20, 0x47}, {0x1E21, 0x67}, {0x1E22, 0x48}, {0x1E23, 0x68}, {0x1E24, 0x48}, {0x1E25, 0x68},
  {0x1E26, 0x48}, {0x1E27, 0x68}, {0x1E28, 0x48}, {0x1E29, 0x68}, {0x1E2A, 0x48}, {0x1E2B, 0x68},
  {0x1E2C, 0x49}, {0x1E2D, 0x69}, {0x1E2E, 0x49}, {0x1E2F, 0x69}, {0x1E30, 0x4B}, {0x1E31, 0x6B},
  {0x1E32, 0x4B}, {0x1E33, 0x6B}, {0x1E34, 0x4B}, {0x1E35, 0x6B}, {0x1E36, 0x4C}, {0x1E37, 0x6C},
  {0x1E38, 0x4C}, {0x1E39, 0x6C}, {0x1E3A, 0x4C}, {0x1E3B, 0x6C}, {0x1E3C, 0x4C}, {0x1E3D, 0x6C},
  {0x1E3E, 0x4D}, {0x1E3F, 0x6D}, {0x1E40, 0x4D}, {0x1E41, 0x6D}, {0x1E42, 0x4D}, {0x1E43, 0x6D},
  {0x1E44, 0x4E}, {0x1E45, 0x6E}, {0x1E46, 0x4E}, {0x1E47, 0x6E}, {0x1E48, 0x4E}, {0x1E49, 0x6E},
  {0x1E4A, 0x4E}, {0x1E4B, 0x6E}, {0x1E4C, 0x4F}, {0x1E4D, 0x6F}, {0x1E4E, 0x4F}, {0x1E4F, 0x6F},
  {0x1E50, 0x4F}, {0x1E51, 0x6F}, {0x1E52, 0x4F}, {0x1E53, 0x6F}, {0x1E54, 0x50}, {0x1E55, 0x70},
  {0x1E56, 0x50}, {0x1E57, 0x70}, {0x1E58, 0x52}, {0x1E59, 0x72}, {0x1E5A, 0x52}, {0x1E5B, 0x72},
  {0x1E5C, 0x52}, {0x1E5D, 0x72}, {0x1E5E, 0x52}, {0x1E5F, 0x72}, {0x1E60, 0x53}, {0x1E61, 0x73},
  {0x1E62, 0x53}, {0x1E63, 0x73}, {0x1E64, 0x53}, {0x1E65, 0x73}, {0x1E66, 0x53}, {0x1E67, 0x73},
  {0x1E68, 0x53}, {0x1E69, 0x73}, {0x1E6A, 0x54}, {0x1E6B, 0x74}, {0x1E6C, 0x54}, {0x1E6D, 0x74},
  {0x1E6E, 0x54}, {0x1E6F, 0x74}, {0x1E70, 0x54}, {0x1E71, 0x74}, {0x1E72, 0x55}, {0x1E73, 0x75},
  {0x1E74, 0x55}, {0x1E75, 0x75}, {0x1E76, 0x55}, {0x1E77, 0x75}, {0x1E78, 0x55}, {0x1E79, 0x75},
  {0x1E7A, 0x55}, {0x1E7B, 0x75}, {0x1E7C, 0x56}, {0x1E7D, 0x76}, {0x1E7E, 0x56}, {0x1E7F, 0x76},
  {0x1E80, 0x57}, {0x1E81, 0x77}, {0x1E82, 0x57}, {0x1E83, 0x77}, {0x1E84, 0x57}, {0x1E85, 0x77},
  {0x1E86, 0x57}, {0x1E87, 0x77}, {0x1E88, 0x57}, {0x1E89, 0x77}, {0x1E8A, 0x58}, {0x1E8B, 0x78},
  {0x1E8C, 0x58}, {0x1E8D, 0x78}, {0x1E8E, 0x59}, {0x1E8F, 0x79}, {0x1E90, 0x5A}, {0x1E91, 0x7A},
  {0x1E92, 0x5A}, {0x1E93, 0x7A}, {0x1E94, 0x5A}, {0x1E95, 0x7A}, {0x1E96, 0x68}, {0x1E97, 0x74},
  {0x1E98, 0x77}, {0x1E99, 0x79}, {0x1E9B, 0x17F}, {0x1EA0, 0x41}, {0x1EA1, 0x61}, {0x1EA2, 0x41},
  {0x1EA3, 0x61}, {0x1EA4, 0x41}, {0x1EA5, 0x61}, {0x1EA6, 0x41}, {0x1EA7, 0x61}, {0x1EA8, 0x41},
  {0x1EA9, 0x61}, {0x1EAA, 0x41}, {0x1EAB, 0x61}, {0x1EAC, 0x41}, {0x1EAD, 0x61}, {0x1EAE, 0x41},
  {0x1EAF, 0x61}, {0x1EB0, 0x41}, {0x1EB1, 0x61}, {0x1EB2, 0x41}, {0x1EB3, 0x61}, {0x1EB4, 0x41},
  {0x1EB5, 0x61}, {0x1EB6, 0x41}, {0x1EB7, 0x61}, {0x1EB8, 0x45}, {0x1EB9, 0x65}, {0x1EBA, 0x45},
  {0x1EBB, 0x65}, {0x1EBC, 0x45}, {0x1EBD, 0x65}, {0x1EBE, 0x45}, {0x1EBF, 0x65}, {0x1EC0, 0x45},
  {0x1EC1, 0x65}, {0x1EC2, 0x45}, {0x1EC3, 0x65}, {0x1EC4, 0x45}, {0x1EC5, 0x65}, {0x1EC6, 0x45},
  {0x1EC7, 0x65}, {0x1EC8, 0x49}, {0x1EC9, 0x69}, {0x1ECA, 0x49}, {0x1ECB, 0x69}, {0x1ECC, 0x4F},
  {0x1ECD, 0x6F}, {0x1ECE, 0x4F}, {0x1ECF, 0x6F}, {0x1ED0, 0x4F}, {0x1ED1, 0x6F}, {0x1ED2, 0x4F},
  {0x1ED3, 0x6F}, {0x1ED4, 0x4F}, {0x1ED5, 0x6F}, {0x1ED6, 0x4F}, {0x1ED7, 0x6F}, {0x1ED8, 0x4F},
  {0x1ED9, 0x6F}, {0x1EDA, 0x4F}, {0x1EDB, 0x6F}, {0x1EDC, 0x4F}, {0x1EDD, 0x6F}, {0x1EDE, 0x4F},
  {0x1EDF, 0x6F}, {0x1EE0, 0x4F}, {0x1EE1, 0x6F}, {0x1EE2, 0x4F}, {0x1EE3, 0x6F}, {0x1EE4, 0x55},
  {0x1EE5, 0x75}, {0x1EE6, 0x55}, {0x1EE7, 0x75}, {0x1EE8, 0x55}, {0x1EE9, 0x75}, {0x1EEA, 0x55},
  {0x1EEB, 0x75}, {0x1EEC, 0x55}, {0x1EED, 0x75}, {0x1EEE, 0x55}, {0x1EEF, 0x75}, {0x1EF0, 0x55},
  {0x1EF1, 0x75}, {0x1EF2, 0x59}, {0x1EF3, 0x79}, {0x1EF4, 0x59}, {0x1EF5, 0x79}, {0x1EF6, 0x59},
  {0x1EF7, 0x79}, {0x1EF8, 0x59}, {0x1EF9, 0x79}, {0x1F00, 0x3B1}, {0x1F01, 0x3B1}, {0x1F02, 0x3B1},
  {0x1F03, 0x3B1}, {0x1F04, 0x3B1}, {0x1F05, 0x3B1}, {0x1F06, 0x3B1}, {0x1F07, 0x3B1}, {0x1F08, 0x391},
  {0x1F09, 0x391}, {0x1F0A, 0x391}, {0x1F0B, 0x391}, {0x1F0C, 0x391}, {0x1F0D, 0x391}, {0x1F0E, 0x391},
  {0x1F0F, 0x391}, {0x1F10, 0x3B5}, {0x1F11, 0x3B5}, {0x1F12, 0x3B5}, {0x1F13, 0x3B5}, {0x1F14, 0x3B5},
  {0x1F15, 0x3B5}, {0x1F18, 0x395}, {0x1F19, 0x395}, {0x1F1A, 0x395}, {0x1F1B, 0x395}, {0x1F1C, 0x395},
  {0x1F1D, 0x395}, {0x1F20, 0x3B7}, {0x1F21, 0x3B7}, {0x1F22, 0x3B7}, {0x1F23, 0x3B7}, {0x1F24, 0x3B7},
  {0x1F25, 0x3B7}, {0x1F26, 0x3B7}, {0x1F27, 0x3B7}, {0x1F28, 0x397}, {0x1F29, 0x397}, {0x1F2A, 0x397},
  {0x1F2B, 0x397}, {0x1F2C, 0x397}, {0x1F2D, 0x397}, {0x1F2E, 0x397}, {0x1F2F, 0x397}, {0x1F30, 0x3B9},
  {0x1F31, 0x3B9}, {0x1F32, 0x3B9}, {0x1F33, 0x3B9}, {0x1F34, 0x3B9}, {0x1F35, 0x3B9}, {0x1F36, 0x3B9},
  {0x1F37, 0x3B9}, {0x1F38, 0x399}, {0x1F39, 0x399}, {0x1F3A, 0x399}, {0x1F3B, 0x399}, {0x1F3C, 0x399},
  {0x1F3D, 0x399}, {0x1F3E, 0x399}, {0x1F3F, 0x399}, {0x1F40, 0x3BF}, {0x1F41, 0x3BF}, {0x1F42, 0x3BF},
  {0x1F43, 0x3BF}, {0x1F44, 0x3BF}, {0x1F45, 0x3BF}, {0x1F48, 0x39F}, {0x1F49, 0x39F}, {0x1F4A, 0x39F},
  {0x1F4B, 0x39F}, {0x1F4C, 0x39F}, {0x1F4D, 0x39F}, {0x1F50, 0x3C5}, {0x1F51, 0x3C5}, {0x1F52, 0x3C5},
  {0x1F53, 0x3C5}, {0x1F54, 0x3C5}, {0x1F55, 0x3C5}, {0x1F56, 0x3C5}, {0x1F57, 0x3C5}, {0x1F59, 0x3A5},
  {0x1F5B, 0x3A5}, {0x1F5D, 0x3A5}, {0x1F5F, 0x3A5}, {0x1F60, 0x3C9}, {0x1F61, 0x3C9}, {0x1F62, 0x3C9},
  {0x1F63, 0x3C9}, {0x1F64, 0x3C9}, {0x1F65, 0x3C9}, {0x1F66, 0x3C9}, {0x1F67, 0x3C9}, {0x1F68, 0x3A9},
  {0x1F69, 0x3A9}, {0x1F6A, 0x3A9}, {0x1F6B, 0x3A9}, {0x1F6C, 0x3A9}, {0x1F6D, 0x3A9}, {0x1F6E, 0x3A9},
  {0x1F6F, 0x3A9}, {0x1F70, 0x3B1}, {0x1F71, 0x3B1}, {0x1F72, 0x3B5}, {0x1F73, 0x3B5}, {0x1F74, 0x3B7},
  {0x1F75, 0x3B7}, {0x1F76, 0x3B9}, {0x1F77, 0x3B9}, {0x1F78, 0x3BF}, {0x1F79, 0x3BF}, {0x1F7A, 0x3C5},
  {0x1F7B, 0x3C5}, {0x1F7C, 0x3C9}, {0x1F7D, 0x3C9}, {0x1F80, 0x3B1}, {0x1F81, 0x3B1}, {0x1F82, 0x3B1},
  {0x1F83, 0x3B1}, {0x1F84, 0x3B1}, {0x1F85, 0x3B1}, {0x1F86, 0x3B1}, {0x1F87, 0x3B1}, {0x1F88, 0x391},
  {0x1F89, 0x391}, {0x1F8A, 0x391}, {0x1F8B, 0x391}, {0x1F8C, 0x391}, {0x1F8D, 0x391}, {0x1F8E, 0x391},
  {0x1F8F, 0x391}, {0x1F90, 0x3B7}, {0x1F91, 0x3B7}, {0x1F92, 0x3B7}, {0x1F93, 0x3B7}, {0x1F94, 0x3B7},
  {0x1F95, 0x3B7}, {0x1F96, 0x3B7}, {0x1F97, 0x3B7}, {0x1F98, 0x397}, {0x1F99, 0x397}, {0x1F9A, 0x397},
  {0x1F9B, 0x397}, {0x1F9C, 0x397}, {0x1F9D, 0x397}, {0x1F9E, 0x397}, {0x1F9F, 0x397}, {0x1FA0, 0x3C9},
  {0x1FA1, 0x3C9}, {0x1FA2, 0x3C9}, {0x1FA3, 0x3C9}, {0x1FA4, 0x3C9}, {0x1FA5, 0x3C9}, {0x1FA6, 0x3C9},
  {0x1FA7, 0x3C9}, {0x1FA8, 0x3A9}, {0x1FA9, 0x3A9}, {0x1FAA, 0x3A9}, {0x1FAB, 0x3A9}, {0x1FAC, 0x3A9},
  {0x1FAD, 0x3A9}, {0x1FAE, 0x3A9}, {0x1FAF, 0x3A9}, {0x1FB0, 0x3B1}, {0x1FB1, 0x3B1}, {0x1FB2, 0x3B1},
  {0x1FB3, 0x3B1}, {0x1FB4, 0x3B1}, {0x1FB6, 0x3B1}, {0x1FB7, 0x3B1}, {0x1FB8, 0x391}, {0x1FB9, 0x391},
  {0x1FBA, 0x391}, {0x1FBB, 0x391}, {0x1FBC, 0x391}, {0x1FBE, 0x3B9}, {0x1FC1, 0xA8}, {0x1FC2, 0x3B7},
  {0x1FC3, 0x3B7}, {0x1FC4, 0x3B7}, {0x1FC6, 0x3B7}, {0x1FC7, 0x3B7}, {0x1FC8, 0x395}, {0x1FC9, 0x395},
  {0x1FCA, 0x397}, {0x1FCB, 0x397}, {0x1FCC, 0x397}, {0x1FCD, 0x1FBF}, {0x1FCE, 0x1FBF}, {0x1FCF, 0x1FBF},
  {0x1FD0, 0x3B9}, {0x1FD1, 0x3B9}, {0x1FD2, 0x3B9}, {0x1FD3, 0x3B9}, {0x1FD6, 0x3B9}, {0x1FD7, 0x3B9},
  {0x1FD8, 0x399}, {0x1FD9, 0x399}, {0x1FDA, 0x399}, {0x1FDB, 0x399}, {0x1FDD, 0x1FFE}, {0x1FDE, 0x1FFE},
  {0x1FDF, 0x1FFE}, {0x1FE0, 0x3C5}, {0x1FE1, 0x3C5}, {0x1FE2, 0x3C5}, {0x1FE3, 0x3C5}, {0x1FE4, 0x3C1},
  {0x1FE5, 0x3C1}, {0x1FE6, 0x3C5}, {0x1FE7, 0x3C5}, {0x1FE8, 0x3A5}, {0x1FE9, 0x3A5}, {0x1FEA, 0x3A5},
  {0x1FEB, 0x3A5}, {0x1FEC, 0x3A1}, {0x1FED, 0xA8}, {0x1FEE, 0xA8}, {0x1FEF, 0x60}, {0x1FF2, 0x3C9},
  {0x1FF3, 0x3C9}, {0x1FF4, 0x3C9}, {0x1FF6, 0x3C9}, {0x1FF7, 0x3C9}, {0x1FF8, 0x39F}, {0x1FF9, 0x39F},
  {0x1FFA, 0x3A9}, {0x1FFB, 0x3A9}, {0x1FFC, 0x3A9}, {0x1FFD, 0xB4}, {0x2000, 0x2002}, {0x2001, 0x2003},
  {0x2126, 0x3A9}, {0x212A, 0x4B}, {0x212B, 0x41}, {0x219A, 0x2190}, {0x219B, 0x2192}, {0x21AE, 0x2194},
  {0x21CD, 0x21D0}, {0x21CE, 0x21D4}, {0x21CF, 0x21D2}, {0x2204, 0x2203}, {0x2209, 0x2208}, {0x220C, 0x220B},
  {0x2224, 0x2223}, {0x2226, 0x2225}, {0x2241, 0x223C}, {0x2244, 0x2243}, {0x2247, 0x2245}, {0x2249, 0x2248},
  {0x2260, 0x3D}, {0x2262, 0x2261}, {0x226D, 0x224D}, {0x226E, 0x3C}, {0x226F, 0x3E}, {0x2270, 0x2264},
  {0x2271, 0x2265}, {0x2274, 0x2272}, {0x2275, 0x2273}, {0x2278, 0x2276}, {0x2279, 0x2277}, {0x2280, 0x227A},
  {0x2281, 0x227B}, {0x2284, 0x2282}, {0x2285, 0x2283}, {0x2288, 0x2286}, {0x2289, 0x2287}, {0x22AC, 0x22A2},
  {0x22AD, 0x22A8}, {0x22AE, 0x22A9}, {0x22AF, 0x22AB}, {0x22E0, 0x227C}, {0x22E1, 0x227D}, {0x22E2, 0x2291},
  {0x22E3, 0x2292}, {0x22EA, 0x22B2}, {0x22EB, 0x22B3}, {0x22EC, 0x22B4}, {0x22ED, 0x22B5}, {0x2329, 0x3008},
  {0x232A, 0x3009}, {0x2ADC, 0x2ADD}, {0x304C, 0x304B}, {0x304E, 0x304D}, {0x3050, 0x304F}, {0x3052, 0x3051},
  {0x3054, 0x3053}, {0x3056, 0x3055}, {0x3058, 0x3057}, {0x305A, 0x3059}, {0x305C, 0x305B}, {0x305E, 0x305D},
  {0x3060, 0x305F}, {0x3062, 0x3061}, {0x3065, 0x3064}, {0x3067, 0x3066}, {0x3069, 0x3068}, {0x3070, 0x306F},
  {0x3071, 0x306F}, {0x3073, 0x3072}, {0x3074, 0x3072}, {0x3076, 0x3075}, {0x3077, 0x3075}, {0x3079, 0x3078},
  {0x307A, 0x3078}, {0x307C, 0x307B}, {0x307D, 0x307B}, {0x3094, 0x3046}, {0x309E, 0x309D}, {0x30AC, 0x30AB},
  {0x30AE, 0x30AD}, {0x30B0, 0x30AF}, {0x30B2, 0x30B1}, {0x30B4, 0x30B3}, {0x30B6, 0x30B5}, {0x30B8, 0x30B7},
  {0x30BA, 0x30B9}, {0x30BC, 0x30BB}, {0x30BE, 0x30BD}, {0x30C0, 0x30BF}, {0x30C2, 0x30C1}, {0x30C5, 0x30C4},
  {0x30C7, 0x30C6}, {0x30C9, 0x30C8}, {0x30D0, 0x30CF}, {0x30D1, 0x30CF}, {0x30D3, 0x30D2}, {0x30D4, 0x30D2},
  {0x30D6, 0x30D5}, {0x30D7, 0x30D5}, {0x30D9, 0x30D8}, {0x30DA, 0x30D8}, {0x30DC, 0x30DB}, {0x30DD, 0x30DB},
  {0x30F4, 0x30A6}, {0x30F7, 0x30EF}, {0x30F8, 0x30F0}, {0x30F9, 0x30F1}, {0x30FA, 0x30F2}, {0x30FE, 0x30FD},
  {0xF900, 0x8C48}, {0xF901, 0x66F4}, {0xF902, 0x8ECA}, {0xF903, 0x8CC8}, {0xF904, 0x6ED1}, {0xF905, 0x4E32},
  {0xF906, 0x53E5}, {0xF907, 0x9F9C}, {0xF908, 0x9F9C}, {0xF909, 0x5951}, {0xF90A, 0x91D1}, {0xF90B, 0x5587},
  {0xF90C, 0x5948}, {0xF90D, 0x61F6}, {0xF90E, 0x7669}, {0xF90F, 0x7F85}, {0xF910, 0x863F}, {0xF911, 0x87BA},
  {0xF912, 0x88F8}, {0xF913, 0x908F}, {0xF914, 0x6A02}, {0xF915, 0x6D1B}, {0xF916, 0x70D9}, {0xF917, 0x73DE},
  {0xF918, 0x843D}, {0xF919, 0x916A}, {0xF91A, 0x99F1}, {0xF91B, 0x4E82}, {0xF91C, 0x5375}, {0xF91D, 0x6B04},
  {0xF91E, 0x721B}, {0xF91F, 0x862D}, {0xF920, 0x9E1E}, {0xF921, 0x5D50}, {0xF922, 0x6FEB}, {0xF923, 0x85CD},
  {0xF924, 0x8964}, {0xF925, 0x62C9}, {0xF926, 0x81D8}, {0xF927, 0x881F}, {0xF928, 0x5ECA}, {0xF929, 0x6717},
  {0xF92A, 0x6D6A}, {0xF92B, 0x72FC}, {0xF92C, 0x90CE}, {0xF92D, 0x4F86}, {0xF92E, 0x51B7}, {0xF92F, 0x52DE},
  {0xF930, 0x64C4}, {0xF931, 0x6AD3}, {0xF932, 0x7210}, {0xF933, 0x76E7}, {0xF934, 0x8001}, {0xF935, 0x8606},
  {0xF936, 0x865C}, {0xF937, 0x8DEF}, {0xF938, 0x9732}, {0xF939, 0x9B6F}, {0xF93A, 0x9DFA}, {0xF93B, 0x788C},
  {0xF93C, 0x797F}, {0xF93D, 0x7DA0}, {0xF93E, 0x83C9}, {0xF93F, 0x9304}, {0xF940, 0x9E7F}, {0xF941, 0x8AD6},
  {0xF942, 0x58DF}, {0xF943, 0x5F04}, {0xF944, 0x7C60}, {0xF945, 0x807E}, {0xF946, 0x7262}, {0xF947, 0x78CA},
  {0xF948, 0x8CC2}, {0xF949, 0x96F7}, {0xF94A, 0x58D8}, {0xF94B, 0x5C62}, {0xF94C, 0x6A13}, {0xF94D, 0x6DDA},
  {0xF94E, 0x6F0F}, {0xF94F, 0x7D2F}, {0xF950, 0x7E37}, {0xF951, 0x964B}, {0xF952, 0x52D2}, {0xF953, 0x808B},
  {0xF954, 0x51DC}, {0xF955, 0x51CC}, {0xF956, 0x7A1C}, {0xF957, 0x7DBE}, {0xF958, 0x83F1}, {0xF959, 0x9675},
  {0xF95A, 0x8B80}, {0xF95B, 0x62CF}, {0xF95C, 0x6A02}, {0xF95D, 0x8AFE}, {0xF95E, 0x4E39}, {0xF95F, 0x5BE7},
  {0xF960, 0x6012}, {0xF961, 0x7387}, {0xF962, 0x7570}, {0xF963, 0x5317}, {0xF964, 0x78FB}, {0xF965, 0x4FBF},
  {0xF966, 0x5FA9}, {0xF967, 0x4E0D}, {0xF968, 0x6CCC}, {0xF969, 0x6578}, {0xF96A, 0x7D22}, {0xF96B, 0x53C3},
  {0xF96C, 0x585E}, {0xF96D, 0x7701}, {0xF96E, 0x8449}, {0xF96F, 0x8AAA}, {0xF970, 0x6BBA}, {0xF971, 0x8FB0},
  {0xF972, 0x6C88}, {0xF973, 0x62FE}, {0xF974, 0x82E5}, {0xF975, 0x63A0}, {0xF976, 0x7565}, {0xF977, 0x4EAE},
  {0xF978, 0x5169}, {0xF979, 0x51C9}, {0xF97A, 0x6881}, {0xF97B, 0x7CE7}, {0xF97C, 0x826F}, {0xF97D, 0x8AD2},
  {0xF97E, 0x91CF}, {0xF97F, 0x52F5}, {0xF980, 0x5442}, {0xF981, 0x5973}, {0xF982, 0x5EEC}, {0xF983, 0x65C5},
  {0xF984, 0x6FFE}, {0xF985, 0x792A}, {0xF986, 0x95AD}, {0xF987, 0x9A6A}, {0xF988, 0x9E97}, {0xF989, 0x9ECE},
  {0xF98A, 0x529B}, {0xF98B, 0x66C6}, {0xF98C, 0x6B77}, {0xF98D, 0x8F62}, {0xF98E, 0x5E74}, {0xF98F, 0x6190},
  {0xF990, 0x6200}, {0xF991, 0x649A}, {0xF992, 0x6F23}, {0xF993, 0x7149}, {0xF994, 0x7489}, {0xF995, 0x79CA},
  {0xF996, 0x7DF4}, {0xF997, 0x806F}, {0xF998, 0x8F26}, {0xF999, 0x84EE}, {0xF99A, 0x9023}, {0xF99B, 0x934A},
  {0xF99C, 0x5217}, {0xF99D, 0x52A3}, {0xF99E, 0x54BD}, {0xF99F, 0x70C8}, {0xF9A0, 0x88C2}, {0xF9A1, 0x8AAA},
  {0xF9A2, 0x5EC9}, {0xF9A3, 0x5FF5}, {0xF9A4, 0x637B}, {0xF9A5, 0x6BAE}, {0xF9A6, 0x7C3E}, {0xF9A7, 0x7375},
  {0xF9A8, 0x4EE4}, {0xF9A9, 0x56F9}, {0xF9AA, 0x5BE7}, {0xF9AB, 0x5DBA}, {0xF9AC, 0x601C}, {0xF9AD, 0x73B2},
  {0xF9AE, 0x7469}, {0xF9AF, 0x7F9A}, {0xF9B0, 0x8046}, {0xF9B1, 0x9234}, {0xF9B2, 0x96F6}, {0xF9B3, 0x9748},
  {0xF9B4, 0x9818}, {0xF9B5, 0x4F8B}, {0xF9B6, 0x79AE}, {0xF9B7, 0x91B4}, {0xF9B8, 0x96B8}, {0xF9B9, 0x60E1},
  {0xF9BA, 0x4E86}, {0xF9BB, 0x50DA}, {0xF9BC, 0x5BEE}, {0xF9BD, 0x5C3F}, {0xF9BE, 0x6599}, {0xF9BF, 0x6A02},
  {0xF9C0, 0x71CE}, {0xF9C1, 0x7642}, {0xF9C2, 0x84FC}, {0xF9C3, 0x907C}, {0xF9C4, 0x9F8D}, {0xF9C5, 0x6688},
  {0xF9C6, 0x962E}, {0xF9C7, 0x5289}, {0xF9C8, 0x677B}, {0xF9C9, 0x67F3}, {0xF9CA, 0x6D41}, {0xF9CB, 0x6E9C},
  {0xF9CC, 0x7409}, {0xF9CD, 0x7559}, {0xF9CE, 0x786B}, {0xF9CF, 0x7D10}, {0xF9D0, 0x985E}, {0xF9D1, 0x516D},
  {0xF9D2, 0x622E}, {0xF9D3, 0x9678}, {0xF9D4, 0x502B}, {0xF9D5, 0x5D19}, {0xF9D6, 0x6DEA}, {0xF9D7, 0x8F2A},
  {0xF9D8, 0x5F8B}, {0xF9D9, 0x6144}, {0xF9DA, 0x6817}, {0xF9DB, 0x7387}, {0xF9DC, 0x9686}, {0xF9DD, 0x5229},
  {0xF9DE, 0x540F}, {0xF9DF, 0x5C65}, {0xF9E0, 0x6613}, {0xF9E1, 0x674E}, {0xF9E2, 0x68A8}, {0xF9E3, 0x6CE5},
  {0xF9E4, 0x7406}, {0xF9E5, 0x75E2}, {0xF9E6, 0x7F79}, {0xF9E7, 0x88CF}, {0xF9E8, 0x88E1}, {0xF9E9, 0x91CC},
  {0xF9EA, 0x96E2}, {0xF9EB, 0x533F}, {0xF9EC, 0x6EBA}, {0xF9ED, 0x541D}, {0xF9EE, 0x71D0}, {0xF9EF, 0x7498},
  {0xF9F0, 0x85FA}, {0xF9F1, 0x96A3}, {0xF9F2, 0x9C57}, {0xF9F3, 0x9E9F}, {0xF9F4, 0x6797}, {0xF9F5, 0x6DCB},
  {0xF9F6, 0x81E8}, {0xF9F7, 0x7ACB}, {0xF9F8, 0x7B20}, {0xF9F9, 0x7C92}, {0xF9FA, 0x72C0}, {0xF9FB, 0x7099},
  {0xF9FC, 0x8B58}, {0xF9FD, 0x4EC0}, {0xF9FE, 0x8336}, {0xF9FF, 0x523A}, {0xFA00, 0x5207}, {0xFA01, 0x5EA6},
  {0xFA02, 0x62D3}, {0xFA03, 0x7CD6}, {0xFA04, 0x5B85}, {0xFA05, 0x6D1E}, {0xFA06, 0x66B4}, {0xFA07, 0x8F3B},
  {0xFA08, 0x884C}, {0xFA09, 0x964D}, {0xFA0A, 0x898B}, {0xFA0B, 0x5ED3}, {0xFA0C, 0x5140}, {0xFA0D, 0x55C0},
  {0xFA10, 0x585A}, {0xFA12, 0x6674}, {0xFA15, 0x51DE}, {0xFA16, 0x732A}, {0xFA17, 0x76CA}, {0xFA18, 0x793C},
  {0xFA19, 0x795E}, {0xFA1A, 0x7965}, {0xFA1B, 0x798F}, {0xFA1C, 0x9756}, {0xFA1D, 0x7CBE}, {0xFA1E, 0x7FBD},
  {0xFA20, 0x8612}, {0xFA22, 0x8AF8}, {0xFA25, 0x9038}, {0xFA26, 0x90FD}, {0xFA2A, 0x98EF}, {0xFA2B, 0x98FC},
  {0xFA2C, 0x9928}, {0xFA2D, 0x9DB4}, {0xFA2E, 0x90DE}, {0xFA2F, 0x96B7}, {0xFA30, 0x4FAE}, {0xFA31, 0x50E7},
  {0xFA32, 0x514D}, {0xFA33, 0x52C9}, {0xFA34, 0x52E4}, {0xFA35, 0x5351}, {0xFA36, 0x559D}, {0xFA37, 0x5606},
  {0xFA38, 0x5668}, {0xFA39, 0x5840}, {0xFA3A, 0x58A8}, {0xFA3B, 0x5C64}, {0xFA3C, 0x5C6E}, {0xFA3D, 0x6094},
  {0xFA3E, 0x6168}, {0xFA3F, 0x618E}, {0xFA40, 0x61F2}, {0xFA41, 0x654F}, {0xFA42, 0x65E2}, {0xFA43, 0x6691},
  {0xFA44, 0x6885}, {0xFA45, 0x6D77}, {0xFA46, 0x6E1A}, {0xFA47, 0x6F22}, {0xFA48, 0x716E}, {0xFA49, 0x722B},
  {0xFA4A, 0x7422}, {0xFA4B, 0x7891}, {0xFA4C, 0x793E}, {0xFA4D, 0x7949}, {0xFA4E, 0x7948}, {0xFA4F, 0x7950},
  {0xFA50, 0x7956}, {0xFA51, 0x795D}, {0xFA52, 0x798D}, {0xFA53, 0x798E}, {0xFA54, 0x7A40}, {0xFA55, 0x7A81},
  {0xFA56, 0x7BC0}, {0xFA57, 0x7DF4}, {0xFA58, 0x7E09}, {0xFA59, 0x7E41}, {0xFA5A, 0x7F72}, {0xFA5B, 0x8005},
  {0xFA5C, 0x81ED}, {0xFA5D, 0x8279}, {0xFA5E, 0x8279}, {0xFA5F, 0x8457}, {0xFA60, 0x8910}, {0xFA61, 0x8996},
  {0xFA62, 0x8B01}, {0xFA63, 0x8B39}, {0xFA64, 0x8CD3}, {0xFA65, 0x8D08}, {0xFA66, 0x8FB6}, {0xFA67, 0x9038},
  {0xFA68, 0x96E3}, {0xFA69, 0x97FF}, {0xFA6A, 0x983B}, {0xFA6B, 0x6075}, {0xFA6C, 0x242EE}, {0xFA6D, 0x8218},
  {0xFA70, 0x4E26}, {0xFA71, 0x51B5}, {0xFA72, 0x5168}, {0xFA73, 0x4F80}, {0xFA74, 0x5145}, {0xFA75, 0x5180},
  {0xFA76, 0x52C7}, {0xFA77, 0x52FA}, {0xFA78, 0x559D}, {0xFA79, 0x5555}, {0xFA7A, 0x5599}, {0xFA7B, 0x55E2},
  {0xFA7C, 0x585A}, {0xFA7D, 0x58B3}, {0xFA7E, 0x5944}, {0xFA7F, 0x5954}, {0xFA80, 0x5A62}, {0xFA81, 0x5B28},
  {0xFA82, 0x5ED2}, {0xFA83, 0x5ED9}, {0xFA84, 0x5F69}, {0xFA85, 0x5FAD}, {0xFA86, 0x60D8}, {0xFA87, 0x614E},
  {0xFA88, 0x6108}, {0xFA89, 0x618E}, {0xFA8A, 0x6160}, {0xFA8B, 0x61F2}, {0xFA8C, 0x6234}, {0xFA8D, 0x63C4},
  {0xFA8E, 0x641C}, {0xFA8F, 0x6452}, {0xFA90, 0x6556}, {0xFA91, 0x6674}, {0xFA92, 0x6717}, {0xFA93, 0x671B},
  {0xFA94, 0x6756}, {0xFA95, 0x6B79}, {0xFA96, 0x6BBA}, {0xFA97, 0x6D41}, {0xFA98, 0x6EDB}, {0xFA99, 0x6ECB},
  {0xFA9A, 0x6F22}, {0xFA9B, 0x701E}, {0xFA9C, 0x716E}, {0xFA9D, 0x77A7}, {0xFA9E, 0x7235}, {0xFA9F, 0x72AF},
  {0xFAA0, 0x732A}, {0xFAA1, 0x7471}, {0xFAA2, 0x7506}, {0xFAA3, 0x753B}, {0xFAA4, 0x761D}, {0xFAA5, 0x761F},
  {0xFAA6, 0x76CA}, {0xFAA7, 0x76DB}, {0xFAA8, 0x76F4}, {0xFAA9, 0x774A}, {0xFAAA, 0x7740}, {0xFAAB, 0x78CC},
  {0xFAAC, 0x7AB1}, {0xFAAD, 0x7BC0}, {0xFAAE, 0x7C7B}, {0xFAAF, 0x7D5B}, {0xFAB0, 0x7DF4}, {0xFAB1, 0x7F3E},
  {0xFAB2, 0x8005}, {0xFAB3, 0x8352}, {0xFAB4, 0x83EF}, {0xFAB5, 0x8779}, {0xFAB6, 0x8941}, {0xFAB7, 0x8986},
  {0xFAB8, 0x8996}, {0xFAB9, 0x8ABF}, {0xFABA, 0x8AF8}, {0xFABB, 0x8ACB}, {0xFABC, 0x8B01}, {0xFABD, 0x8AFE},
  {0xFABE, 0x8AED}, {0xFABF, 0x8B39}, {0xFAC0, 0x8B8A}, {0xFAC1, 0x8D08}, {0xFAC2, 0x8F38}, {0xFAC3, 0x9072},
  {0xFAC4, 0x9199}, {0xFAC5, 0x9276}, {0xFAC6, 0x967C}, {0xFAC7, 0x96E3}, {0xFAC8, 0x9756}, {0xFAC9, 0x97DB},
  {0xFACA, 0x97FF}, {0xFACB, 0x980B}, {0xFACC, 0x983B}, {0xFACD, 0x9B12}, {0xFACE, 0x9F9C}, {0xFACF, 0x2284A},
  {0xFAD0, 0x22844}, {0xFAD1, 0x233D5}, {0xFAD2, 0x3B9D}, {0xFAD3, 0x4018}, {0xFAD4, 0x4039}, {0xFAD5, 0x25249},
  {0xFAD6, 0x25CD0}, {0xFAD7, 0x27ED3}, {0xFAD8, 0x9F43}, {0xFAD9, 0x9F8E}, {0xFB1D, 0x5D9}, {0xFB1F, 0x5F2},
  {0xFB2A, 0x5E9}, {0xFB2B, 0x5E9}, {0xFB2C, 0x5E9}, {0xFB2D, 0x5E9}, {0xFB2E, 0x5D0}, {0xFB2F, 0x5D0},
  {0xFB30, 0x5D0}, {0xFB31, 0x5D1}, {0xFB32, 0x5D2}, {0xFB33, 0x5D3}, {0xFB34, 0x5D4}, {0xFB35, 0x5D5},
  {0xFB36, 0x5D6}, {0xFB38, 0x5D8}, {0xFB39, 0x5D9}, {0xFB3A, 0x5DA}, {0xFB3B, 0x5DB}, {0xFB3C, 0x5DC},
  {0xFB3E, 0x5DE}, {0xFB40, 0x5E0}, {0xFB41, 0x5E1}, {0xFB43, 0x5E3}, {0xFB44, 0x5E4}, {0xFB46, 0x5E6},
  {0xFB47, 0x5E7}, {0xFB48, 0x5E8}, {0xFB49, 0x5E9}, {0xFB4A, 0x5EA}, {0xFB4B, 0x5D5}, {0xFB4C, 0x5D1},
  {0xFB4D, 0x5DB}, {0xFB4E, 0x5E4}, {0x105C9, 0x105D2}, {0x105E4, 0x105DA}, {0x1109A, 0x11099}, {0x1109C, 0x1109B},
  {0x110AB, 0x110A5}, {0x11385, 0x11384}, {0x114BB, 0x114B9}, {0x2F800, 0x4E3D}, {0x2F801, 0x4E38}, {0x2F802, 0x4E41},
  {0x2F803, 0x20122}, {0x2F804, 0x4F60}, {0x2F805, 0x4FAE}, {0x2F806, 0x4FBB}, {0x2F807, 0x5002}, {0x2F808, 0x507A},
  {0x2F809, 0x5099}, {0x2F80A, 0x50E7}, {0x2F80B, 0x50CF}, {0x2F80C, 0x349E}, {0x2F80D, 0x2063A}, {0x2F80E, 0x514D},
  {0x2F80F, 0x5154}, {0x2F810, 0x5164}, {0x2F811, 0x5177}, {0x2F812, 0x2051C}, {0x2F813, 0x34B9}, {0x2F814, 0x5167},
  {0x2F815, 0x518D}, {0x2F816, 0x2054B}, {0x2F817, 0x5197}, {0x2F818, 0x51A4}, {0x2F819, 0x4ECC}, {0x2F81A, 0x51AC},
  {0x2F81B, 0x51B5}, {0x2F81C, 0x291DF}, {0x2F81D, 0x51F5}, {0x2F81E, 0x5203}, {0x2F81F, 0x34DF}, {0x2F820, 0x523B},
  {0x2F821, 0x5246}, {0x2F822, 0x5272}, {0x2F823, 0x5277}, {0x2F824, 0x3515}, {0x2F825, 0x52C7}, {0x2F826, 0x52C9},
  {0x2F827, 0x52E4}, {0x2F828, 0x52FA}, {0x2F829, 0x5305}, {0x2F82A, 0x5306}, {0x2F82B, 0x5317}, {0x2F82C, 0x5349},
  {0x2F82D, 0x5351}, {0x2F82E, 0x535A}, {0x2F82F, 0x5373}, {0x2F830, 0x537D}, {0x2F831, 0x537F}, {0x2F832, 0x537F},
  {0x2F833, 0x537F}, {0x2F834, 0x20A2C}, {0x2F835, 0x7070}, {0x2F836, 0x53CA}, {0x2F837, 0x53DF}, {0x2F838, 0x20B63},
  {0x2F839, 0x53EB}, {0x2F83A, 0x53F1}, {0x2F83B, 0x5406}, {0x2F83C, 0x549E}, {0x2F83D, 0x5438}, {0x2F83E, 0x5448},
  {0x2F83F, 0x5468}, {0x2F840, 0x54A2}, {0x2F841, 0x54F6}, {0x2F842, 0x5510}, {0x2F843, 0x5553}, {0x2F844, 0x5563},
  {0x2F845, 0x5584}, {0x2F846, 0x5584}, {0x2F847, 0x5599}, {0x2F848, 0x55AB}, {0x2F849, 0x55B3}, {0x2F84A, 0x55C2},
  {0x2F84B, 0x5716}, {0x2F84C, 0x5606}, {0x2F84D, 0x5717}, {0x2F84E, 0x5651}, {0x2F84F, 0x5674}, {0x2F850, 0x5207},
  {0x2F851, 0x58EE}, {0x2F852, 0x57CE}, {0x2F853, 0x57F4}, {0x2F854, 0x580D}, {0x2F855, 0x578B}, {0x2F856, 0x5832},
  {0x2F857, 0x5831}, {0x2F858, 0x58AC}, {0x2F859, 0x214E4}, {0x2F85A, 0x58F2}, {0x2F85B, 0x58F7}, {0x2F85C, 0x5906},
  {0x2F85D, 0x591A}, {0x2F85E, 0x5922}, {0x2F85F, 0x5962}, {0x2F860, 0x216A8}, {0x2F861, 0x216EA}, {0x2F862, 0x59EC},
  {0x2F863, 0x5A1B}, {0x2F864, 0x5A27}, {0x2F865, 0x59D8}, {0x2F866, 0x5A66}, {0x2F867, 0x36EE}, {0x2F868, 0x36FC},
  {0x2F869, 0x5B08}, {0x2F86A, 0x5B3E}, {0x2F86B, 0x5B3E}, {0x2F86C, 0x219C8}, {0x2F86D, 0x5BC3}, {0x2F86E, 0x5BD8},
  {0x2F86F, 0x5BE7}, {0x2F870, 0x5BF3}, {0x2F871, 0x21B18}, {0x2F872, 0x5BFF}, {0x2F873, 0x5C06}, {0x2F874, 0x5F53},
  {0x2F875, 0x5C22}, {0x2F876, 0x3781}, {0x2F877, 0x5C60}, {0x2F878, 0x5C6E}, {0x2F879, 0x5CC0}, {0x2F87A, 0x5C8D},
  {0x2F87B, 0x21DE4}, {0x2F87C, 0x5D43}, {0x2F87D, 0x21DE6}, {0x2F87E, 0x5D6E}, {0x2F87F, 0x5D6B}, {0x2F880, 0x5D7C},
  {0x2F881, 0x5DE1}, {0x2F882, 0x5DE2}, {0x2F883, 0x382F}, {0x2F884, 0x5DFD}, {0x2F885, 0x5E28}, {0x2F886, 0x5E3D},
  {0x2F887, 0x5E69}, {0x2F888, 0x3862}, {0x2F889, 0x22183}, {0x2F88A, 0x387C}, {0x2F88B, 0x5EB0}, {0x2F88C, 0x5EB3},
  {0x2F88D, 0x5EB6}, {0x2F88E, 0x5ECA}, {0x2F88F, 0x2A392}, {0x2F890, 0x5EFE}, {0x2F891, 0x22331}, {0x2F892, 0x22331},
  {0x2F893, 0x8201}, {0x2F894, 0x5F22}, {0x2F895, 0x5F22}, {0x2F896, 0x38C7}, {0x2F897, 0x232B8}, {0x2F898, 0x261DA},
  {0x2F899, 0x5F62}, {0x2F89A, 0x5F6B}, {0x2F89B, 0x38E3}, {0x2F89C, 0x5F9A}, {0x2F89D, 0x5FCD}, {0x2F89E, 0x5FD7},
  {0x2F89F, 0x5FF9}, {0x2F8A0, 0x6081}, {0x2F8A1, 0x393A}, {0x2F8A2, 0x391C}, {0x2F8A3, 0x6094}, {0x2F8A4, 0x226D4},
  {0x2F8A5, 0x60C7}, {0x2F8A6, 0x6148}, {0x2F8A7, 0x614C}, {0x2F8A8, 0x614E}, {0x2F8A9, 0x614C}, {0x2F8AA, 0x617A},
  {0x2F8AB, 0x618E}, {0x2F8AC, 0x61B2}, {0x2F8AD, 0x61A4}, {0x2F8AE, 0x61AF}, {0x2F8AF, 0x61DE}, {0x2F8B0, 0x61F2},
  {0x2F8B1, 0x61F6}, {0x2F8B2, 0x6210}, {0x2F8B3, 0x621B}, {0x2F8B4, 0x625D}, {0x2F8B5, 0x62B1}, {0x2F8B6, 0x62D4},
  {0x2F8B7, 0x6350}, {0x2F8B8, 0x22B0C}, {0x2F8B9, 0x633D}, {0x2F8BA, 0x62FC}, {0x2F8BB, 0x6368}, {0x2F8BC, 0x6383},
  {0x2F8BD, 0x63E4}, {0x2F8BE, 0x22BF1}, {0x2F8BF, 0x6422}, {0x2F8C0, 0x63C5}, {0x2F8C1, 0x63A9}, {0x2F8C2, 0x3A2E},
  {0x2F8C3, 0x6469}, {0x2F8C4, 0x647E}, {0x2F8C5, 0x649D}, {0x2F8C6, 0x6477}, {0x2F8C7, 0x3A6C}, {0x2F8C8, 0x654F},
  {0x2F8C9, 0x656C}, {0x2F8CA, 0x2300A}, {0x2F8CB, 0x65E3}, {0x2F8CC, 0x66F8}, {0x2F8CD, 0x6649}, {0x2F8CE, 0x3B19},
  {0x2F8CF, 0x6691}, {0x2F8D0, 0x3B08}, {0x2F8D1, 0x3AE4}, {0x2F8D2, 0x5192}, {0x2F8D3, 0x5195}, {0x2F8D4, 0x6700},
  {0x2F8D5, 0x669C}, {0x2F8D6, 0x80AD}, {0x2F8D7, 0x43D9}, {0x2F8D8, 0x6717}, {0x2F8D9, 0x671B}, {0x2F8DA, 0x6721},
  {0x2F8DB, 0x675E}, {0x2F8DC, 0x6753}, {0x2F8DD, 0x233C3}, {0x2F8DE, 0x3B49}, {0x2F8DF, 0x67FA}, {0x2F8E0, 0x6785},
  {0x2F8E1, 0x6852}, {0x2F8E2, 0x6885}, {0x2F8E3, 0x2346D}, {0x2F8E4, 0x688E}, {0x2F8E5, 0x681F}, {0x2F8E6, 0x6914},
  {0x2F8E7, 0x3B9D}, {0x2F8E8, 0x6942}, {0x2F8E9, 0x69A3}, {0x2F8EA, 0x69EA}, {0x2F8EB, 0x6AA8}, {0x2F8EC, 0x236A3},
  {0x2F8ED, 0x6ADB}, {0x2F8EE, 0x3C18}, {0x2F8EF, 0x6B21}, {0x2F8F0, 0x238A7}, {0x2F8F1, 0x6B54}, {0x2F8F2, 0x3C4E},
  {0x2F8F3, 0x6B72}, {0x2F8F4, 0x6B9F}, {0x2F8F5, 0x6BBA}, {0x2F8F6, 0x6BBB}, {0x2F8F7, 0x23A8D}, {0x2F8F8, 0x21D0B},
  {0x2F8F9, 0x23AFA}, {0x2F8FA, 0x6C4E}, {0x2F8FB, 0x23CBC}, {0x2F8FC, 0x6CBF}, {0x2F8FD, 0x6CCD}, {0x2F8FE, 0x6C67},
  {0x2F8FF, 0x6D16}, {0x2F900, 0x6D3E}, {0x2F901, 0x6D77}, {0x2F902, 0x6D41}, {0x2F903, 0x6D69}, {0x2F904, 0x6D78},
  {0x2F905, 0x6D85}, {0x2F906, 0x23D1E}, {0x2F907, 0x6D34}, {0x2F908, 0x6E2F}, {0x2F909, 0x6E6E}, {0x2F90A, 0x3D33},
  {0x2F90B, 0x6ECB}, {0x2F90C, 0x6EC7}, {0x2F90D, 0x23ED1}, {0x2F90E, 0x6DF9}, {0x2F90F, 0x6F6E}, {0x2F910, 0x23F5E},
  {0x2F911, 0x23F8E}, {0x2F912, 0x6FC6}, {0x2F913, 0x7039}, {0x2F914, 0x701E}, {0x2F915, 0x701B}, {0x2F916, 0x3D96},
  {0x2F917, 0x704A}, {0x2F918, 0x707D}, {0x2F919, 0x7077}, {0x2F91A, 0x70AD}, {0x2F91B, 0x20525}, {0x2F91C, 0x7145},
  {0x2F91D, 0x24263}, {0x2F91E, 0x719C}, {0x2F91F, 0x243AB}, {0x2F920, 0x7228}, {0x2F921, 0x7235}, {0x2F922, 0x7250},
  {0x2F923, 0x24608}, {0x2F924, 0x7280}, {0x2F925, 0x7295}, {0x2F926, 0x24735}, {0x2F927, 0x24814}, {0x2F928, 0x737A},
  {0x2F929, 0x738B}, {0x2F92A, 0x3EAC}, {0x2F92B, 0x73A5}, {0x2F92C, 0x3EB8}, {0x2F92D, 0x3EB8}, {0x2F92E, 0x7447},
  {0x2F92F, 0x745C}, {0x2F930, 0x7471}, {0x2F931, 0x7485}, {0x2F932, 0x74CA}, {0x2F933, 0x3F1B}, {0x2F934, 0x7524},
  {0x2F935, 0x24C36}, {0x2F936, 0x753E}, {0x2F937, 0x24C92}, {0x2F938, 0x7570}, {0x2F939, 0x2219F}, {0x2F93A, 0x7610},
  {0x2F93B, 0x24FA1}, {0x2F93C, 0x24FB8}, {0x2F93D, 0x25044}, {0x2F93E, 0x3FFC}, {0x2F93F, 0x4008}, {0x2F940, 0x76F4},
  {0x2F941, 0x250F3}, {0x2F942, 0x250F2}, {0x2F943, 0x25119}, {0x2F944, 0x25133}, {0x2F945, 0x771E}, {0x2F946, 0x771F},
  {0x2F947, 0x771F}, {0x2F948, 0x774A}, {0x2F949, 0x4039}, {0x2F94A, 0x778B}, {0x2F94B, 0x4046}, {0x2F94C, 0x4096},
  {0x2F94D, 0x2541D}, {0x2F94E, 0x784E}, {0x2F94F, 0x788C}, {0x2F950, 0x78CC}, {0x2F951, 0x40E3}, {0x2F952, 0x25626},
  {0x2F953, 0x7956}, {0x2F954, 0x2569A}, {0x2F955, 0x256C5}, {0x2F956, 0x798F}, {0x2F957, 0x79EB}, {0x2F958, 0x412F},
  {0x2F959, 0x7A40}, {0x2F95A, 0x7A4A}, {0x2F95B, 0x7A4F}, {0x2F95C, 0x2597C}, {0x2F95D, 0x25AA7}, {0x2F95E, 0x25AA7},
  {0x2F95F, 0x7AEE}, {0x2F960, 0x4202}, {0x2F961, 0x25BAB}, {0x2F962, 0x7BC6}, {0x2F963, 0x7BC9}, {0x2F964, 0x4227},
  {0x2F965, 0x25C80}, {0x2F966, 0x7CD2}, {0x2F967, 0x42A0}, {0x2F968, 0x7CE8}, {0x2F969, 0x7CE3}, {0x2F96A, 0x7D00},
  {0x2F96B, 0x25F86}, {0x2F96C, 0x7D63}, {0x2F96D, 0x4301}, {0x2F96E, 0x7DC7}, {0x2F96F, 0x7E02}, {0x2F970, 0x7E45},
  {0x2F971, 0x4334}, {0x2F972, 0x26228}, {0x2F973, 0x26247}, {0x2F974, 0x4359}, {0x2F975, 0x262D9}, {0x2F976, 0x7F7A},
  {0x2F977, 0x2633E}, {0x2F978, 0x7F95}, {0x2F979, 0x7FFA}, {0x2F97A, 0x8005}, {0x2F97B, 0x264DA}, {0x2F97C, 0x26523},
  {0x2F97D, 0x8060}, {0x2F97E, 0x265A8}, {0x2F97F, 0x8070}, {0x2F980, 0x2335F}, {0x2F981, 0x43D5}, {0x2F982, 0x80B2},
  {0x2F983, 0x8103}, {0x2F984, 0x440B}, {0x2F985, 0x813E}, {0x2F986, 0x5AB5}, {0x2F987, 0x267A7}, {0x2F988, 0x267B5},
  {0x2F989, 0x23393}, {0x2F98A, 0x2339C}, {0x2F98B, 0x8201}, {0x2F98C, 0x8204}, {0x2F98D, 0x8F9E}, {0x2F98E, 0x446B},
  {0x2F98F, 0x8291}, {0x2F990, 0x828B}, {0x2F991, 0x829D}, {0x2F992, 0x52B3}, {0x2F993, 0x82B1}, {0x2F994, 0x82B3},
  {0x2F995, 0x82BD}, {0x2F996, 0x82E6}, {0x2F997, 0x26B3C}, {0x2F998, 0x82E5}, {0x2F999, 0x831D}, {0x2F99A, 0x8363},
  {0x2F99B, 0x83AD}, {0x2F99C, 0x8323}, {0x2F99D, 0x83BD}, {0x2F99E, 0x83E7}, {0x2F99F, 0x8457}, {0x2F9A0, 0x8353},
  {0x2F9A1, 0x83CA}, {0x2F9A2, 0x83CC}, {0x2F9A3, 0x83DC}, {0x2F9A4, 0x26C36}, {0x2F9A5, 0x26D6B}, {0x2F9A6, 0x26CD5},
  {0x2F9A7, 0x452B}, {0x2F9A8, 0x84F1}, {0x2F9A9, 0x84F3}, {0x2F9AA, 0x8516}, {0x2F9AB, 0x273CA}, {0x2F9AC, 0x8564},
  {0x2F9AD, 0x26F2C}, {0x2F9AE, 0x455D}, {0x2F9AF, 0x4561}, {0x2F9B0, 0x26FB1}, {0x2F9B1, 0x270D2}, {0x2F9B2, 0x456B},
  {0x2F9B3, 0x8650}, {0x2F9B4, 0x865C}, {0x2F9B5, 0x8667}, {0x2F9B6, 0x8669}, {0x2F9B7, 0x86A9}, {0x2F9B8, 0x8688},
  {0x2F9B9, 0x870E}, {0x2F9BA, 0x86E2}, {0x2F9BB, 0x8779}, {0x2F9BC, 0x8728}, {0x2F9BD, 0x876B}, {0x2F9BE, 0x8786},
  {0x2F9BF, 0x45D7}, {0x2F9C0, 0x87E1}, {0x2F9C1, 0x8801}, {0x2F9C2, 0x45F9}, {0x2F9C3, 0x8860}, {0x2F9C4, 0x8863},
  {0x2F9C5, 0x27667}, {0x2F9C6, 0x88D7}, {0x2F9C7, 0x88DE}, {0x2F9C8, 0x4635}, {0x2F9C9, 0x88FA}, {0x2F9CA, 0x34BB},
  {0x2F9CB, 0x278AE}, {0x2F9CC, 0x27966}, {0x2F9CD, 0x46BE}, {0x2F9CE, 0x46C7}, {0x2F9CF, 0x8AA0}, {0x2F9D0, 0x8AED},
  {0x2F9D1, 0x8B8A}, {0x2F9D2, 0x8C55}, {0x2F9D3, 0x27CA8}, {0x2F9D4, 0x8CAB}, {0x2F9D5, 0x8CC1}, {0x2F9D6, 0x8D1B},
  {0x2F9D7, 0x8D77}, {0x2F9D8, 0x27F2F}, {0x2F9D9, 0x20804}, {0x2F9DA, 0x8DCB}, {0x2F9DB, 0x8DBC}, {0x2F9DC, 0x8DF0},
  {0x2F9DD, 0x208DE}, {0x2F9DE, 0x8ED4}, {0x2F9DF, 0x8F38}, {0x2F9E0, 0x285D2}, {0x2F9E1, 0x285ED}, {0x2F9E2, 0x9094},
  {0x2F9E3, 0x90F1}, {0x2F9E4, 0x9111}, {0x2F9E5, 0x2872E}, {0x2F9E6, 0x911B}, {0x2F9E7, 0x9238}, {0x2F9E8, 0x92D7},
  {0x2F9E9, 0x92D8}, {0x2F9EA, 0x927C}, {0x2F9EB, 0x93F9}, {0x2F9EC, 0x9415}, {0x2F9ED, 0x28BFA}, {0x2F9EE, 0x958B},
  {0x2F9EF, 0x4995}, {0x2F9F0, 0x95B7}, {0x2F9F1, 0x28D77}, {0x2F9F2, 0x49E6}, {0x2F9F3, 0x96C3}, {0x2F9F4, 0x5DB2},
  {0x2F9F5, 0x9723}, {0x2F9F6, 0x29145}, {0x2F9F7, 0x2921A}, {0x2F9F8, 0x4A6E}, {0x2F9F9, 0x4A76}, {0x2F9FA, 0x97E0},
  {0x2F9FB, 0x2940A}, {0x2F9FC, 0x4AB2}, {0x2F9FD, 0x29496}, {0x2F9FE, 0x980B}, {0x2F9FF, 0x980B}, {0x2FA00, 0x9829},
  {0x2FA01, 0x295B6}, {0x2FA02, 0x98E2}, {0x2FA03, 0x4B33}, {0x2FA04, 0x9929}, {0x2FA05, 0x99A7}, {0x2FA06, 0x99C2},
  {0x2FA07, 0x99FE}, {0x2FA08, 0x4BCE}, {0x2FA09, 0x29B30}, {0x2FA0A, 0x9B12}, {0x2FA0B, 0x9C40}, {0x2FA0C, 0x9CFD},
  {0x2FA0D, 0x4CCE}, {0x2FA0E, 0x4CED}, {0x2FA0F, 0x9D67}, {0x2FA10, 0x2A0CE}, {0x2FA11, 0x4CF8}, {0x2FA12, 0x2A105},
  {0x2FA13, 0x2A20E}, {0x2FA14, 0x2A291}, {0x2FA15, 0x9EBB}, {0x2FA16, 0x4D56}, {0x2FA17, 0x9EF9}, {0x2FA18, 0x9EFE},
  {0x2FA19, 0x9F05}, {0x2FA1A, 0x9F0F}, {0x2FA1B, 0x9F16}, {0x2FA1C, 0x9F3B}, {0x2FA1D, 0x2A600},
};

std::string strip_accents(std::string_view s) {
  std::string r;
  r.reserve(s.size());
  const size_t n = sizeof ACCENTED / sizeof ACCENTED[0];
  for (size_t i = 0; i < s.size();) {
    unsigned char c = (unsigned char)s[i];
    if (c < 0x80) {
      r.push_back(char(c));
      ++i;
      continue;
    }
    uint32_t cp = utf8_next(s, i);
    // Combining marks (as left by a decomposed string) go.
    if ((cp >= 0x300 && cp <= 0x36F) || (cp >= 0x1AB0 && cp <= 0x1AFF) || (cp >= 0x1DC0 && cp <= 0x1DFF) ||
        (cp >= 0x20D0 && cp <= 0x20FF) || (cp >= 0xFE20 && cp <= 0xFE2F))
      continue;
    size_t lo = 0, hi = n;
    while (lo < hi) {
      size_t mid = (lo + hi) / 2;
      if (ACCENTED[mid][0] < cp)
        lo = mid + 1;
      else
        hi = mid;
    }
    utf8_put(r, lo < n && ACCENTED[lo][0] == cp ? ACCENTED[lo][1] : cp);
  }
  return r;
}

// ------------------------------------------------------------ math functions

int64_t gcd_f::operator()(int64_t a, int64_t b) const {
  uint64_t x = a < 0 ? 0 - uint64_t(a) : uint64_t(a), y = b < 0 ? 0 - uint64_t(b) : uint64_t(b);
  while (y) {
    uint64_t t = x % y;
    x = y;
    y = t;
  }
  if (x > uint64_t(INT64_MAX))
    fail("Out of Range Error: gcd value is out of range");
  return int64_t(x);
}

int64_t lcm_f::operator()(int64_t a, int64_t b) const {
  if (a == 0 || b == 0)
    return 0;
  int64_t g = gcd_f{}(a, b), r;
  if (__builtin_mul_overflow(a / g, b, &r))
    fail("Out of Range Error: lcm value is out of range");
  return r < 0 ? -r : r;
}

__int128 factorial_f::operator()(int64_t n) const {
  __int128 r = 1;
  for (int64_t i = 2; i <= n; ++i)
    if (__builtin_mul_overflow(r, __int128(i), &r))
      fail("Out of Range Error: Value out of range");
  return r;
}

// ---------------------------------------------------------- string functions

std::string left_f::operator()(std::string_view s, int64_t n) const {
  int64_t len = utf8_len(s);
  int64_t keep = n >= 0 ? std::min(n, len) : std::max<int64_t>(0, len + n);
  return std::string(s.substr(0, utf8_offset(s, keep)));
}

std::string right_f::operator()(std::string_view s, int64_t n) const {
  int64_t len = utf8_len(s);
  int64_t skip = n >= 0 ? std::max<int64_t>(0, len - n) : std::min(len, -n);
  return std::string(s.substr(utf8_offset(s, skip)));
}

static std::string pad(std::string_view s, int64_t n, std::string_view p, bool left) {
  if (n <= 0)
    return std::string();
  int64_t len = utf8_len(s);
  if (n <= len)
    return std::string(s.substr(0, utf8_offset(s, n)));
  if (p.empty())
    fail(std::string("Invalid Input Error: Insufficient padding in ") + (left ? "LPAD." : "RPAD."));
  std::string fill;
  std::vector<uint32_t> pc = code_points(p);
  for (int64_t i = 0; i < n - len; ++i)
    utf8_put(fill, pc[size_t(i) % pc.size()]);
  return left ? fill + std::string(s) : std::string(s) + fill;
}

std::string lpad_f::operator()(std::string_view s, int64_t n, std::string_view p) const {
  return pad(s, n, p, true);
}

std::string rpad_f::operator()(std::string_view s, int64_t n, std::string_view p) const {
  return pad(s, n, p, false);
}

std::string repeat_f::operator()(std::string_view s, int64_t n) const {
  std::string r;
  if (n > 0 && !s.empty()) {
    if (uint64_t(n) * s.size() > (uint64_t(1) << 32))
      fail("Out of Range Error: repeat result is too large");
    r.reserve(size_t(n) * s.size());
    for (int64_t i = 0; i < n; ++i)
      r += s;
  }
  return r;
}

std::string reverse_f::operator()(std::string_view s) const {
  std::vector<uint32_t> cp = code_points(s);
  std::string r;
  r.reserve(s.size());
  for (size_t i = cp.size(); i-- > 0;)
    utf8_put(r, cp[i]);
  return r;
}

int64_t strpos_f::operator()(std::string_view s, std::string_view p) const {
  size_t at = s.find(p);
  if (at == std::string_view::npos)
    return 0;
  return utf8_len(s.substr(0, at)) + 1;
}

std::string split_part_f::operator()(std::string_view s, std::string_view d, int64_t i) const {
  std::vector<std::string_view> parts;
  if (d.empty()) {
    for (size_t k = 0; k < s.size();) {
      size_t b = k;
      utf8_next(s, k);
      parts.push_back(s.substr(b, k - b));
    }
  } else {
    size_t pos = 0, hit;
    while ((hit = s.find(d, pos)) != std::string_view::npos) {
      parts.push_back(s.substr(pos, hit - pos));
      pos = hit + d.size();
    }
    parts.push_back(s.substr(pos));
  }
  int64_t n = int64_t(parts.size());
  int64_t k = i > 0 ? i - 1 : n + i;
  if (i == 0 || k < 0 || k >= n)
    return std::string();
  return std::string(parts[size_t(k)]);
}

int32_t ascii_f::operator()(std::string_view s) const {
  if (s.empty())
    return 0;
  size_t i = 0;
  return int32_t(utf8_next(s, i));
}

std::string chr_f::operator()(int32_t cp) const {
  if (cp < 0 || cp > 0x10FFFF || (cp >= 0xD800 && cp <= 0xDFFF))
    fail("Invalid Input Error: Invalid UTF8 Codepoint " + to_text(cp));
  std::string r;
  utf8_put(r, uint32_t(cp));
  return r;
}

std::string trim_chars(std::string_view s, std::string_view chars, int mode) {
  std::vector<uint32_t> set = code_points(chars), cp = code_points(s);
  auto in = [&](uint32_t c) { return std::find(set.begin(), set.end(), c) != set.end(); };
  size_t b = 0, e = cp.size();
  if (mode != 2)
    while (b < e && in(cp[b]))
      ++b;
  if (mode != 1)
    while (e > b && in(cp[e - 1]))
      --e;
  std::string r;
  for (size_t i = b; i < e; ++i)
    utf8_put(r, cp[i]);
  return r;
}

std::string translate_f::operator()(std::string_view s, std::string_view from,
                                    std::string_view to) const {
  std::vector<uint32_t> f = code_points(from), t = code_points(to);
  std::string r;
  for (uint32_t c : code_points(s)) {
    auto it = std::find(f.begin(), f.end(), c);
    if (it == f.end())
      utf8_put(r, c);
    else if (size_t(it - f.begin()) < t.size())
      utf8_put(r, t[size_t(it - f.begin())]);
  }
  return r;
}

int64_t levenshtein_f::operator()(std::string_view a, std::string_view b) const {
  std::vector<int64_t> prev(b.size() + 1), cur(b.size() + 1);
  for (size_t j = 0; j <= b.size(); ++j)
    prev[j] = int64_t(j);
  for (size_t i = 1; i <= a.size(); ++i) {
    cur[0] = int64_t(i);
    for (size_t j = 1; j <= b.size(); ++j)
      cur[j] = std::min({prev[j] + 1, cur[j - 1] + 1, prev[j - 1] + (a[i - 1] != b[j - 1])});
    std::swap(prev, cur);
  }
  return prev[b.size()];
}

// Unrestricted Damerau-Levenshtein distance (transpositions of non-adjacent
// edits allowed).
int64_t damerau_levenshtein_f::operator()(std::string_view a, std::string_view b) const {
  size_t n = a.size(), m = b.size();
  int64_t inf = int64_t(n + m);
  std::vector<std::vector<int64_t>> d(n + 2, std::vector<int64_t>(m + 2));
  d[0][0] = inf;
  for (size_t i = 0; i <= n; ++i) {
    d[i + 1][0] = inf;
    d[i + 1][1] = int64_t(i);
  }
  for (size_t j = 0; j <= m; ++j) {
    d[0][j + 1] = inf;
    d[1][j + 1] = int64_t(j);
  }
  int64_t last_row[256] = {0};
  for (size_t i = 1; i <= n; ++i) {
    size_t db = 0;
    for (size_t j = 1; j <= m; ++j) {
      size_t i1 = size_t(last_row[(unsigned char)b[j - 1]]), j1 = db;
      int64_t cost = 1;
      if (a[i - 1] == b[j - 1]) {
        cost = 0;
        db = j;
      }
      d[i + 1][j + 1] = std::min({d[i][j] + cost, d[i + 1][j] + 1, d[i][j + 1] + 1,
                                  d[i1][j1] + int64_t(i - i1 - 1) + 1 + int64_t(j - j1 - 1)});
    }
    last_row[(unsigned char)a[i - 1]] = int64_t(i);
  }
  return d[n + 1][m + 1];
}

int64_t hamming_f::operator()(std::string_view a, std::string_view b) const {
  if (a.size() != b.size())
    fail("Invalid Input Error: Mismatch Function: Strings must be of equal length!");
  int64_t n = 0;
  for (size_t i = 0; i < a.size(); ++i)
    n += a[i] != b[i];
  return n;
}

double jaccard_f::operator()(std::string_view a, std::string_view b) const {
  if (a.empty() || b.empty())
    fail("Invalid Input Error: Jaccard Function: An argument too short!");
  bool x[256] = {false}, y[256] = {false};
  for (char c : a)
    x[(unsigned char)c] = true;
  for (char c : b)
    y[(unsigned char)c] = true;
  int both = 0, any = 0;
  for (int i = 0; i < 256; ++i) {
    both += x[i] && y[i];
    any += x[i] || y[i];
  }
  return double(both) / double(any);
}

double jaro_similarity_f::operator()(std::string_view a, std::string_view b) const {
  if (a.empty() || b.empty())
    return 0.0;
  size_t w = std::max(a.size(), b.size()) / 2;
  w = w > 0 ? w - 1 : 0;
  std::vector<bool> ma(a.size()), mb(b.size());
  size_t m = 0;
  for (size_t i = 0; i < a.size(); ++i) {
    size_t lo = i >= w ? i - w : 0, hi = std::min(b.size(), i + w + 1);
    for (size_t j = lo; j < hi; ++j)
      if (!mb[j] && a[i] == b[j]) {
        ma[i] = mb[j] = true;
        ++m;
        break;
      }
  }
  if (m == 0)
    return 0.0;
  size_t t = 0, k = 0;
  for (size_t i = 0; i < a.size(); ++i) {
    if (!ma[i])
      continue;
    while (!mb[k])
      ++k;
    t += a[i] != b[k];
    ++k;
  }
  double md = double(m);
  return (md / double(a.size()) + md / double(b.size()) + (md - double(t) / 2.0) / md) / 3.0;
}

double jaro_winkler_similarity_f::operator()(std::string_view a, std::string_view b) const {
  double j = jaro_similarity_f{}(a, b);
  if (j <= 0.7)
    return j;
  size_t l = 0;
  while (l < 4 && l < a.size() && l < b.size() && a[l] == b[l])
    ++l;
  return j + double(l) * 0.1 * (1.0 - j);
}

// ------------------------------------------------------------------ hashing

static std::string hex(const uint8_t* d, size_t n) {
  static const char* digits = "0123456789abcdef";
  std::string r;
  for (size_t i = 0; i < n; ++i) {
    r.push_back(digits[d[i] >> 4]);
    r.push_back(digits[d[i] & 15]);
  }
  return r;
}

static std::vector<uint8_t> md_pad(std::string_view s, bool big_endian) {
  std::vector<uint8_t> m(s.begin(), s.end());
  uint64_t bits = uint64_t(s.size()) * 8;
  m.push_back(0x80);
  while (m.size() % 64 != 56)
    m.push_back(0);
  for (int i = 0; i < 8; ++i)
    m.push_back(uint8_t(big_endian ? bits >> (56 - 8 * i) : bits >> (8 * i)));
  return m;
}

static inline uint32_t rotl(uint32_t x, int c) { return (x << c) | (x >> (32 - c)); }
static inline uint32_t rotr(uint32_t x, int c) { return (x >> c) | (x << (32 - c)); }

std::string blob_text(std::string_view b) {
  static const char* hex = "0123456789ABCDEF";
  std::string out;
  out.reserve(b.size());
  for (unsigned char c : b) {
    if (c >= 0x20 && c < 0x7F && c != '\'' && c != '"' && c != '\\') {
      out += char(c);
    } else {
      out += "\\x";
      out += hex[c >> 4];
      out += hex[c & 15];
    }
  }
  return out;
}

bool blob_parse(std::string_view s, std::string& out, std::string* err) {
  out.clear();
  auto nib = [](char h) {
    return h >= '0' && h <= '9' ? h - '0' : (h | 32) >= 'a' && (h | 32) <= 'f' ? (h | 32) - 'a' + 10 : -1;
  };
  for (size_t i = 0; i < s.size(); ++i) {
    unsigned char c = s[i];
    if (c >= 0x80) {
      if (err)
        *err = "Conversion Error: Invalid byte encountered in STRING -> BLOB conversion of string \"" +
               std::string(s) + "\". All non-ascii characters must be escaped with hex codes (e.g. \\xAA)";
      return false;
    }
    if (c != '\\') {
      out += char(c);
      continue;
    }
    if (i + 3 >= s.size() || s[i + 1] != 'x' || nib(s[i + 2]) < 0 || nib(s[i + 3]) < 0) {
      if (err)
        *err = "Conversion Error: Invalid hex escape code encountered in string -> blob conversion of string \"" +
               std::string(s) + "\"";
      return false;
    }
    out += char(nib(s[i + 2]) * 16 + nib(s[i + 3]));
    i += 3;
  }
  return true;
}

std::string blob_parse_f::operator()(std::string_view s) const {
  std::string out, err;
  if (!blob_parse(s, out, &err))
    fail(err);
  return out;
}

std::string blob_decode_f::operator()(std::string_view b) const {
  if (!utf8_valid(b))
    fail("Conversion Error: Failure in decode: could not convert blob to UTF8 string, the blob contained "
         "invalid UTF8 characters");
  return std::string(b);
}

std::string blob_hex_f::operator()(std::string_view b) const {
  static const char* hex = "0123456789ABCDEF";
  std::string out;
  for (unsigned char c : b) {
    out += hex[c >> 4];
    out += hex[c & 15];
  }
  return out;
}

std::string unhex_f::operator()(std::string_view s) const {
  auto nib = [](char h) {
    return h >= '0' && h <= '9' ? h - '0' : (h | 32) >= 'a' && (h | 32) <= 'f' ? (h | 32) - 'a' + 10 : -1;
  };
  std::string out;
  size_t i = 0;
  if (s.size() % 2) {
    if (nib(s[0]) < 0)
      fail("Invalid Input Error: Invalid input for hex digit: " + std::string(1, s[0]));
    out += char(nib(s[0]));
    i = 1;
  }
  for (; i < s.size(); i += 2) {
    int a = nib(s[i]), b = nib(s[i + 1]);
    if (a < 0 || b < 0)
      fail("Invalid Input Error: Invalid input for hex digit: " + std::string(1, a < 0 ? s[i] : s[i + 1]));
    out += char(a * 16 + b);
  }
  return out;
}

std::string to_base64_f::operator()(std::string_view b) const {
  static const char* t = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  std::string out;
  size_t i = 0;
  for (; i + 2 < b.size(); i += 3) {
    uint32_t v = uint32_t((unsigned char)b[i]) << 16 | uint32_t((unsigned char)b[i + 1]) << 8 | (unsigned char)b[i + 2];
    out += t[v >> 18];
    out += t[(v >> 12) & 63];
    out += t[(v >> 6) & 63];
    out += t[v & 63];
  }
  if (i < b.size()) {
    uint32_t v = uint32_t((unsigned char)b[i]) << 16;
    if (i + 1 < b.size())
      v |= uint32_t((unsigned char)b[i + 1]) << 8;
    out += t[v >> 18];
    out += t[(v >> 12) & 63];
    out += i + 1 < b.size() ? t[(v >> 6) & 63] : '=';
    out += '=';
  }
  return out;
}

std::string from_base64_f::operator()(std::string_view s) const {
  auto val = [](char c) {
    return c >= 'A' && c <= 'Z' ? c - 'A' : c >= 'a' && c <= 'z' ? c - 'a' + 26 : c >= '0' && c <= '9' ? c - '0' + 52
           : c == '+' ? 62 : c == '/' ? 63 : -1;
  };
  if (s.size() % 4)
    fail("Conversion Error: Could not decode string \"" + std::string(s) +
         "\" as base64: length must be a multiple of 4");
  std::string out;
  for (size_t i = 0; i < s.size(); i += 4) {
    int v[4];
    int pad = 0;
    for (int k = 0; k < 4; ++k) {
      if (s[i + k] == '=' && i + 4 == s.size() && k >= 2) {
        v[k] = 0;
        ++pad;
      } else if ((v[k] = val(s[i + k])) < 0 || pad) {
        fail("Conversion Error: Could not decode string \"" + std::string(s) + "\" as base64: invalid byte value '" +
             std::string(1, s[i + k]) + "' at position " + std::to_string(i + k));
      }
    }
    uint32_t x = uint32_t(v[0]) << 18 | uint32_t(v[1]) << 12 | uint32_t(v[2]) << 6 | uint32_t(v[3]);
    out += char(x >> 16);
    if (pad < 2)
      out += char((x >> 8) & 255);
    if (pad < 1)
      out += char(x & 255);
  }
  return out;
}

std::string md5_f::operator()(std::string_view s) const {
  static const uint32_t K[64] = {
      0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613,
      0xfd469501, 0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193,
      0xa679438e, 0x49b40821, 0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d,
      0x02441453, 0xd8a1e681, 0xe7d3fbc8, 0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed,
      0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a, 0xfffa3942, 0x8771f681, 0x6d9d6122,
      0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70, 0x289b7ec6, 0xeaa127fa,
      0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665, 0xf4292244,
      0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
      0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb,
      0xeb86d391};
  static const int R[64] = {7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
                            5, 9,  14, 20, 5, 9,  14, 20, 5, 9,  14, 20, 5, 9,  14, 20,
                            4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
                            6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21};
  uint32_t h[4] = {0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476};
  std::vector<uint8_t> m = md_pad(s, false);
  for (size_t off = 0; off < m.size(); off += 64) {
    uint32_t w[16];
    for (int i = 0; i < 16; ++i)
      w[i] = uint32_t(m[off + 4 * i]) | uint32_t(m[off + 4 * i + 1]) << 8 |
             uint32_t(m[off + 4 * i + 2]) << 16 | uint32_t(m[off + 4 * i + 3]) << 24;
    uint32_t a = h[0], b = h[1], c = h[2], d = h[3];
    for (int i = 0; i < 64; ++i) {
      uint32_t f;
      int g;
      if (i < 16) {
        f = (b & c) | (~b & d);
        g = i;
      } else if (i < 32) {
        f = (d & b) | (~d & c);
        g = (5 * i + 1) % 16;
      } else if (i < 48) {
        f = b ^ c ^ d;
        g = (3 * i + 5) % 16;
      } else {
        f = c ^ (b | ~d);
        g = (7 * i) % 16;
      }
      uint32_t t = d;
      d = c;
      c = b;
      b = b + rotl(a + f + K[i] + w[g], R[i]);
      a = t;
    }
    h[0] += a;
    h[1] += b;
    h[2] += c;
    h[3] += d;
  }
  uint8_t out[16];
  for (int i = 0; i < 16; ++i)
    out[i] = uint8_t(h[i / 4] >> (8 * (i % 4)));
  return hex(out, 16);
}

std::string sha1_f::operator()(std::string_view s) const {
  uint32_t h[5] = {0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0};
  std::vector<uint8_t> m = md_pad(s, true);
  for (size_t off = 0; off < m.size(); off += 64) {
    uint32_t w[80];
    for (int i = 0; i < 16; ++i)
      w[i] = uint32_t(m[off + 4 * i]) << 24 | uint32_t(m[off + 4 * i + 1]) << 16 |
             uint32_t(m[off + 4 * i + 2]) << 8 | uint32_t(m[off + 4 * i + 3]);
    for (int i = 16; i < 80; ++i)
      w[i] = rotl(w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16], 1);
    uint32_t a = h[0], b = h[1], c = h[2], d = h[3], e = h[4];
    for (int i = 0; i < 80; ++i) {
      uint32_t f, k;
      if (i < 20) {
        f = (b & c) | (~b & d);
        k = 0x5A827999;
      } else if (i < 40) {
        f = b ^ c ^ d;
        k = 0x6ED9EBA1;
      } else if (i < 60) {
        f = (b & c) | (b & d) | (c & d);
        k = 0x8F1BBCDC;
      } else {
        f = b ^ c ^ d;
        k = 0xCA62C1D6;
      }
      uint32_t t = rotl(a, 5) + f + e + k + w[i];
      e = d;
      d = c;
      c = rotl(b, 30);
      b = a;
      a = t;
    }
    h[0] += a;
    h[1] += b;
    h[2] += c;
    h[3] += d;
    h[4] += e;
  }
  uint8_t out[20];
  for (int i = 0; i < 20; ++i)
    out[i] = uint8_t(h[i / 4] >> (24 - 8 * (i % 4)));
  return hex(out, 20);
}

std::string sha256_f::operator()(std::string_view s) const {
  static const uint32_t K[64] = {
      0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
      0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
      0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
      0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
      0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
      0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
      0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
      0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
      0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
      0xc67178f2};
  uint32_t h[8] = {0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
                   0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19};
  std::vector<uint8_t> m = md_pad(s, true);
  for (size_t off = 0; off < m.size(); off += 64) {
    uint32_t w[64];
    for (int i = 0; i < 16; ++i)
      w[i] = uint32_t(m[off + 4 * i]) << 24 | uint32_t(m[off + 4 * i + 1]) << 16 |
             uint32_t(m[off + 4 * i + 2]) << 8 | uint32_t(m[off + 4 * i + 3]);
    for (int i = 16; i < 64; ++i) {
      uint32_t s0 = rotr(w[i - 15], 7) ^ rotr(w[i - 15], 18) ^ (w[i - 15] >> 3);
      uint32_t s1 = rotr(w[i - 2], 17) ^ rotr(w[i - 2], 19) ^ (w[i - 2] >> 10);
      w[i] = w[i - 16] + s0 + w[i - 7] + s1;
    }
    uint32_t a = h[0], b = h[1], c = h[2], d = h[3], e = h[4], f = h[5], g = h[6], hh = h[7];
    for (int i = 0; i < 64; ++i) {
      uint32_t S1 = rotr(e, 6) ^ rotr(e, 11) ^ rotr(e, 25);
      uint32_t ch = (e & f) ^ (~e & g);
      uint32_t t1 = hh + S1 + ch + K[i] + w[i];
      uint32_t S0 = rotr(a, 2) ^ rotr(a, 13) ^ rotr(a, 22);
      uint32_t mj = (a & b) ^ (a & c) ^ (b & c);
      uint32_t t2 = S0 + mj;
      hh = g;
      g = f;
      f = e;
      e = d + t1;
      d = c;
      c = b;
      b = a;
      a = t1 + t2;
    }
    h[0] += a;
    h[1] += b;
    h[2] += c;
    h[3] += d;
    h[4] += e;
    h[5] += f;
    h[6] += g;
    h[7] += hh;
  }
  uint8_t out[32];
  for (int i = 0; i < 32; ++i)
    out[i] = uint8_t(h[i / 4] >> (24 - 8 * (i % 4)));
  return hex(out, 32);
}

// ---------------------------------------------------------- pattern matching

// GLOB: `*` any characters, `?` one character, `[abc]`, `[a-z]` and
// `[!abc]` classes, `\` escapes the next character.
static bool glob_rec(std::string_view s, size_t si, std::string_view p, size_t pi) {
  while (pi < p.size()) {
    char c = p[pi];
    if (c == '*') {
      while (pi < p.size() && p[pi] == '*')
        ++pi;
      if (pi == p.size())
        return true;
      for (size_t k = si; k <= s.size(); ++k)
        if ((k == s.size() || !utf8_cont(s[k])) && glob_rec(s, k, p, pi))
          return true;
      return false;
    }
    if (si >= s.size())
      return false;
    size_t next = si;
    uint32_t sc = utf8_next(s, next);
    if (c == '?') {
      ++pi;
    } else if (c == '[') {
      size_t k = pi + 1;
      bool neg = k < p.size() && (p[k] == '!' || p[k] == '^');
      if (neg)
        ++k;
      bool hit = false, first = true;
      while (k < p.size() && (first || p[k] != ']')) {
        first = false;
        uint32_t lo = utf8_next(p, k);
        if (k + 1 < p.size() && p[k] == '-' && p[k + 1] != ']') {
          ++k;
          uint32_t hi = utf8_next(p, k);
          hit |= sc >= lo && sc <= hi;
        } else {
          hit |= sc == lo;
        }
      }
      if (k >= p.size())
        return false; // unterminated class
      if (hit == neg)
        return false;
      pi = k + 1;
    } else {
      if (c == '\\' && pi + 1 < p.size())
        ++pi;
      uint32_t pc = utf8_next(p, pi);
      if (pc != sc)
        return false;
    }
    si = next;
  }
  return si == s.size();
}

bool glob_match(std::string_view s, std::string_view p) { return glob_rec(s, 0, p, 0); }

bool like_escape_match(std::string_view s, std::string_view p, std::string_view esc, bool ci) {
  if (esc.size() > 1)
    fail("Invalid Input Error: Like pattern escape must be a single character");
  // Tokens: 0 = literal byte, 1 = '_', 2 = '%'.
  std::vector<std::pair<int, char>> t;
  for (size_t i = 0; i < p.size(); ++i) {
    if (!esc.empty() && p[i] == esc[0]) {
      if (i + 1 >= p.size())
        fail("Invalid Input Error: Like pattern must not end with escape character!");
      t.push_back({0, p[++i]});
    } else if (p[i] == '_') {
      t.push_back({1, 0});
    } else if (p[i] == '%') {
      t.push_back({2, 0});
    } else {
      t.push_back({0, p[i]});
    }
  }
  auto eq = [ci](char a, char b) {
    return ci ? std::tolower((unsigned char)a) == std::tolower((unsigned char)b) : a == b;
  };
  size_t si = 0, ti = 0, star = SIZE_MAX, mark = 0;
  while (si < s.size()) {
    if (ti < t.size() && (t[ti].first == 1 || (t[ti].first == 0 && eq(t[ti].second, s[si])))) {
      ++si;
      ++ti;
    } else if (ti < t.size() && t[ti].first == 2) {
      star = ti++;
      mark = si;
    } else if (star != SIZE_MAX) {
      ti = star + 1;
      si = ++mark;
    } else {
      return false;
    }
  }
  while (ti < t.size() && t[ti].first == 2)
    ++ti;
  return ti == t.size();
}

// ------------------------------------------------------- regular expressions
//
// A small RE2-compatible engine: the pattern is parsed into a tree, compiled
// to a program and run as a Pike VM, which is linear in the input and has
// RE2's leftmost-first (Perl) match semantics. Supported: literals, `.`,
// classes with ranges, negation and [:posix:] names, \d \w \s (ASCII, as in
// RE2), \pL \p{Lu} \p{Ll} \pN, anchors ^ $ \A \z \b \B, groups (capturing,
// (?:...), (?P<name>...)), inline flags (?i) (?s) (?is:...), alternation and
// greedy or lazy quantifiers * + ? {n} {n,} {n,m}.

namespace {

uint32_t cp_lookup(const uint32_t (*t)[2], size_t n, uint32_t cp) {
  size_t lo = 0, hi = n;
  while (lo < hi) {
    size_t mid = (lo + hi) / 2;
    if (t[mid][0] < cp)
      lo = mid + 1;
    else
      hi = mid;
  }
  return lo < n && t[lo][0] == cp ? t[lo][1] : cp;
}
uint32_t cp_lower(uint32_t c) {
  if (c < 0x80)
    return uint32_t(std::tolower(int(c)));
  return cp_lookup(CASE_LOWER, sizeof CASE_LOWER / sizeof CASE_LOWER[0], c);
}
uint32_t cp_upper(uint32_t c) {
  if (c < 0x80)
    return uint32_t(std::toupper(int(c)));
  return cp_lookup(CASE_UPPER, sizeof CASE_UPPER / sizeof CASE_UPPER[0], c);
}
bool is_word(uint32_t c) {
  return (c >= '0' && c <= '9') || (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || c == '_';
}
// Unicode letters, approximated: cased letters, plus the large uncased
// scripts (CJK, Hangul, kana, Arabic, Hebrew, Indic, Thai).
bool is_letter(uint32_t c) {
  if (c < 0x80)
    return (c | 0x20) >= 'a' && (c | 0x20) <= 'z';
  if (cp_lower(c) != c || cp_upper(c) != c)
    return true;
  static const uint32_t R[][2] = {
      {0xAA, 0xAA},       {0xBA, 0xBA},       {0xDF, 0xDF},       {0x5D0, 0x5EA},
      {0x620, 0x64A},     {0x671, 0x6D3},     {0x904, 0x939},     {0x985, 0x9B9},
      {0xE01, 0xE30},     {0x1100, 0x11FF},   {0x3041, 0x3096},   {0x30A1, 0x30FA},
      {0x3400, 0x4DBF},   {0x4E00, 0x9FFF},   {0xAC00, 0xD7A3},   {0xF900, 0xFAFF},
      {0x20000, 0x2FA1F}};
  for (auto& r : R)
    if (c >= r[0] && c <= r[1])
      return true;
  return false;
}
bool is_digit_u(uint32_t c) {
  return (c >= '0' && c <= '9') || (c >= 0x660 && c <= 0x669) || (c >= 0x6F0 && c <= 0x6F9) ||
         (c >= 0x966 && c <= 0x96F) || (c >= 0xFF10 && c <= 0xFF19);
}

struct Class {
  std::vector<std::pair<uint32_t, uint32_t>> ranges;
  // Unicode properties: 1 letter, 2 upper, 3 lower, 4 digit; negative = negated.
  std::vector<int> props;
  bool neg = false;
  bool has(uint32_t c) const {
    for (auto& r : ranges)
      if (c >= r.first && c <= r.second)
        return true;
    for (int p : props) {
      int a = p < 0 ? -p : p;
      bool in = a == 1   ? is_letter(c)
                : a == 2 ? is_letter(c) && cp_lower(c) != c
                : a == 3 ? is_letter(c) && cp_upper(c) != c
                         : is_digit_u(c);
      if (in != (p < 0))
        return true;
    }
    return false;
  }
};

enum Op : uint8_t { CHAR, ANY, ANY_NL, CLASS, SPLIT, JMP, SAVE, MATCH, BOT, EOT, WORDB, NWORDB };

struct Inst {
  Op op;
  bool icase = false;
  uint32_t c = 0; // CHAR: code point (folded if icase); CLASS: index; SAVE: slot
  int x = 0, y = 0;
};

struct Node {
  enum Kind { EMPTY, LIT, DOT, CLS, CAT, ALT, REP, CAP, ASSERT } k = EMPTY;
  uint32_t c = 0;
  int cls = 0, cap = 0, min = 0, max = 0;
  bool greedy = true, icase = false, dotnl = false;
  Op assert_op = BOT;
  std::vector<Node> kids;
};

struct Prog {
  std::vector<Inst> code;
  std::vector<Class> classes;
  int ngroups = 0;
};

struct Parser {
  std::string_view p;
  size_t i = 0;
  Prog& prog;
  int ncap = 0;

  [[noreturn]] void err(const std::string& what) {
    fail("Invalid Input Error: " + what + ": " + std::string(p));
  }
  bool more() const { return i < p.size(); }
  uint32_t next() { return utf8_next(p, i); }
  uint32_t peek() const {
    size_t k = i;
    return utf8_next(p, k);
  }

  Node alt(bool ic, bool dn) {
    Node first = cat(ic, dn);
    if (!more() || p[i] != '|')
      return first;
    Node n;
    n.k = Node::ALT;
    n.kids.push_back(std::move(first));
    while (more() && p[i] == '|') {
      ++i;
      n.kids.push_back(cat(ic, dn));
    }
    return n;
  }

  Node cat(bool& ic, bool& dn) {
    Node n;
    n.k = Node::CAT;
    while (more() && p[i] != '|' && p[i] != ')') {
      // Inline flags that apply to the rest of the group: (?i)
      if (p.substr(i, 2) == "(?" && i + 2 < p.size()) {
        size_t k = i + 2;
        bool on = true, a = ic, b = dn;
        while (k < p.size() && std::strchr("ismU-", p[k])) {
          if (p[k] == '-')
            on = false;
          else if (p[k] == 'i')
            a = on;
          else if (p[k] == 's')
            b = on;
          ++k;
        }
        if (k < p.size() && p[k] == ')' && k > i + 2) {
          ic = a;
          dn = b;
          i = k + 1;
          continue;
        }
      }
      n.kids.push_back(repeat(atom(ic, dn)));
    }
    return n;
  }

  int number() {
    if (!more() || !std::isdigit((unsigned char)p[i]))
      return -1;
    int v = 0;
    while (more() && std::isdigit((unsigned char)p[i])) {
      v = v * 10 + (p[i++] - '0');
      if (v > 1000)
        err("bad repetition operator");
    }
    return v;
  }

  Node repeat(Node a) {
    while (more()) {
      int lo, hi;
      size_t save = i;
      char c = p[i];
      if (c == '*') {
        lo = 0;
        hi = -1;
        ++i;
      } else if (c == '+') {
        lo = 1;
        hi = -1;
        ++i;
      } else if (c == '?') {
        lo = 0;
        hi = 1;
        ++i;
      } else if (c == '{') {
        ++i;
        lo = number();
        if (lo < 0) { // a literal '{'
          i = save;
          return a;
        }
        hi = lo;
        if (more() && p[i] == ',') {
          ++i;
          hi = number();
        }
        if (!more() || p[i] != '}') {
          i = save;
          return a;
        }
        ++i;
        if (hi >= 0 && hi < lo)
          err("bad repetition operator");
      } else {
        return a;
      }
      if (a.k == Node::EMPTY || a.k == Node::ASSERT)
        err("missing argument to repetition operator");
      if (a.k == Node::REP)
        err("bad repetition operator");
      Node r;
      r.k = Node::REP;
      r.min = lo;
      r.max = hi;
      if (more() && p[i] == '?') {
        r.greedy = false;
        ++i;
      }
      r.kids.push_back(std::move(a));
      a = std::move(r);
    }
    return a;
  }

  Node lit(uint32_t c, bool ic) {
    Node n;
    n.k = Node::LIT;
    n.icase = ic && cp_lower(c) != cp_upper(c);
    n.c = n.icase ? cp_lower(c) : c;
    return n;
  }

  Node cls_node(Class c) {
    prog.classes.push_back(std::move(c));
    Node n;
    n.k = Node::CLS;
    n.cls = int(prog.classes.size() - 1);
    return n;
  }

  // Perl classes \d \w \s (and negations) into `c`; false if `e` is none.
  static bool perl_class(char e, Class& c) {
    switch (e) {
    case 'd': c.ranges.push_back({'0', '9'}); return true;
    case 'w':
      c.ranges.insert(c.ranges.end(), {{'0', '9'}, {'A', 'Z'}, {'a', 'z'}, {'_', '_'}});
      return true;
    case 's':
      c.ranges.insert(c.ranges.end(), {{'\t', '\n'}, {'\f', '\r'}, {' ', ' '}});
      return true;
    default: return false;
    }
  }

  static Class negated(Class c) {
    Class r;
    uint32_t lo = 0;
    std::sort(c.ranges.begin(), c.ranges.end());
    for (auto& [a, b] : c.ranges) {
      if (a > lo)
        r.ranges.push_back({lo, a - 1});
      lo = std::max(lo, b + 1);
    }
    if (lo <= 0x10FFFF)
      r.ranges.push_back({lo, 0x10FFFF});
    return r;
  }

  // \pL, \p{Lu}, \PL ... after the `p` or `P`.
  int unicode_prop() {
    std::string name;
    if (more() && p[i] == '{') {
      size_t close = p.find('}', i);
      if (close == std::string_view::npos)
        err("invalid character class range");
      name = std::string(p.substr(i + 1, close - i - 1));
      i = close + 1;
    } else if (more()) {
      name = std::string(1, p[i++]);
    }
    if (name == "L" || name == "Letter")
      return 1;
    if (name == "Lu")
      return 2;
    if (name == "Ll")
      return 3;
    if (name == "N" || name == "Nd")
      return 4;
    err("invalid character class range");
  }

  uint32_t escape_char(char e) {
    switch (e) {
    case 'n': return '\n';
    case 't': return '\t';
    case 'r': return '\r';
    case 'f': return '\f';
    case 'v': return '\v';
    case 'a': return 7;
    case '0': return 0;
    case 'x': {
      uint32_t v = 0;
      auto hexv = [](char h) -> int {
        return std::isdigit((unsigned char)h) ? h - '0' : (std::tolower(h) - 'a' + 10);
      };
      if (more() && p[i] == '{') {
        ++i;
        while (more() && p[i] != '}')
          v = v * 16 + uint32_t(hexv(p[i++]));
        ++i;
      } else {
        for (int k = 0; k < 2 && more() && std::isxdigit((unsigned char)p[i]); ++k)
          v = v * 16 + uint32_t(hexv(p[i++]));
      }
      return v;
    }
    default:
      if (std::isalnum((unsigned char)e))
        err(std::string("invalid escape sequence: \\") + e);
      return (unsigned char)e;
    }
  }

  void add_icase(Class& c, uint32_t a, uint32_t b, bool ic) {
    c.ranges.push_back({a, b});
    if (!ic)
      return;
    if (b - a > 0x3000) // a huge range: covers its own case variants well enough
      return;
    for (uint32_t x = a; x <= b; ++x) {
      uint32_t l = cp_lower(x), u = cp_upper(x);
      if (l != x)
        c.ranges.push_back({l, l});
      if (u != x)
        c.ranges.push_back({u, u});
    }
  }

  Node bracket(bool ic) {
    Class c;
    bool neg = false;
    if (more() && p[i] == '^') {
      neg = true;
      ++i;
    }
    bool first = true;
    while (true) {
      if (!more())
        err("missing ]");
      if (p[i] == ']' && !first)
        break;
      first = false;
      if (p.substr(i, 2) == "[:") {
        size_t close = p.find(":]", i + 2);
        if (close != std::string_view::npos) {
          std::string name(p.substr(i + 2, close - i - 2));
          bool pn = !name.empty() && name[0] == '^';
          if (pn)
            name = name.substr(1);
          Class pc;
          static const std::pair<const char*, const char*> POSIX[] = {
              {"alnum", "09AZaz"}, {"alpha", "AZaz"}, {"ascii", "\x01\x7f"},
              {"blank", "\t\t  "}, {"cntrl", "\x01\x1f\x7f\x7f"}, {"digit", "09"},
              {"graph", "!~"}, {"lower", "az"}, {"print", " ~"},
              {"punct", "!/:@[`{~"}, {"space", "\t\r  "}, {"upper", "AZ"},
              {"word", "09AZaz__"}, {"xdigit", "09AFaf"}};
          bool found = false;
          for (auto& [n, r] : POSIX)
            if (name == n) {
              found = true;
              for (const char* q = r; *q; q += 2)
                pc.ranges.push_back({(unsigned char)q[0], (unsigned char)q[1]});
            }
          if (name == "ascii")
            pc.ranges = {{0, 0x7F}};
          if (!found)
            err("invalid character class range");
          if (pn)
            pc = negated(pc);
          c.ranges.insert(c.ranges.end(), pc.ranges.begin(), pc.ranges.end());
          i = close + 2;
          continue;
        }
      }
      uint32_t lo;
      if (p[i] == '\\') {
        ++i;
        if (!more())
          err("trailing \\");
        char e = p[i++];
        Class pc;
        if (perl_class(char(std::tolower(e)), pc)) {
          if (std::isupper((unsigned char)e))
            pc = negated(pc);
          c.ranges.insert(c.ranges.end(), pc.ranges.begin(), pc.ranges.end());
          continue;
        }
        if (e == 'p' || e == 'P') {
          int pr = unicode_prop();
          c.props.push_back(e == 'P' ? -pr : pr);
          continue;
        }
        lo = escape_char(e);
      } else {
        lo = next();
      }
      uint32_t hi = lo;
      if (i + 1 < p.size() && p[i] == '-' && p[i + 1] != ']') {
        ++i;
        if (p[i] == '\\') {
          ++i;
          if (!more())
            err("trailing \\");
          hi = escape_char(p[i++]);
        } else {
          hi = next();
        }
        if (hi < lo)
          err("invalid character class range");
      }
      add_icase(c, lo, hi, ic);
    }
    ++i; // ]
    c.neg = neg;
    return cls_node(std::move(c));
  }

  Node atom(bool ic, bool dn) {
    uint32_t c = next();
    switch (c) {
    case '(': {
      Node n;
      bool capture = true;
      bool ic2 = ic, dn2 = dn;
      if (more() && p[i] == '?') {
        ++i;
        if (p.substr(i, 2) == "P<" || (more() && p[i] == '<' && p.substr(i, 2) != "<=" &&
                                       p.substr(i, 2) != "<!")) {
          size_t close = p.find('>', i);
          if (close == std::string_view::npos)
            err("invalid named capture group");
          i = close + 1;
        } else {
          capture = false;
          bool on = true;
          while (more() && p[i] != ':' && p[i] != ')') {
            char f = p[i++];
            if (f == '-')
              on = false;
            else if (f == 'i')
              ic2 = on;
            else if (f == 's')
              dn2 = on;
            else if (f != 'm' && f != 'U')
              err("invalid or unsupported Perl syntax");
          }
          if (!more() || p[i] != ':')
            err("missing argument to repetition operator");
          ++i;
        }
      }
      int cap = capture ? ++ncap : 0;
      Node inner = alt(ic2, dn2);
      if (!more() || p[i] != ')')
        err("missing )");
      ++i;
      if (!capture)
        return inner;
      n.k = Node::CAP;
      n.cap = cap;
      n.kids.push_back(std::move(inner));
      return n;
    }
    case ')': err("unexpected )");
    case '[': return bracket(ic);
    case '.': {
      Node n;
      n.k = Node::DOT;
      n.dotnl = dn;
      return n;
    }
    case '^':
    case '$': {
      Node n;
      n.k = Node::ASSERT;
      n.assert_op = c == '^' ? BOT : EOT;
      return n;
    }
    case '*':
    case '+':
    case '?': err("missing argument to repetition operator");
    case '\\': {
      if (!more())
        err("trailing \\");
      char e = p[i++];
      Class pc;
      if (perl_class(char(std::tolower(e)), pc)) {
        if (std::isupper((unsigned char)e))
          pc = negated(pc);
        return cls_node(std::move(pc));
      }
      if (e == 'p' || e == 'P') {
        Class uc;
        int pr = unicode_prop();
        uc.props.push_back(e == 'P' ? -pr : pr);
        return cls_node(std::move(uc));
      }
      if (e == 'A' || e == 'z' || e == 'b' || e == 'B') {
        Node n;
        n.k = Node::ASSERT;
        n.assert_op = e == 'A' ? BOT : e == 'z' ? EOT : e == 'b' ? WORDB : NWORDB;
        return n;
      }
      if (e == 'Q') { // \Q...\E literal text
        size_t close = p.find("\\E", i);
        std::string_view q = p.substr(i, close == std::string_view::npos ? p.npos : close - i);
        i = close == std::string_view::npos ? p.size() : close + 2;
        Node n;
        n.k = Node::CAT;
        for (size_t k = 0; k < q.size();)
          n.kids.push_back(lit(utf8_next(q, k), ic));
        return n;
      }
      return lit(escape_char(e), ic);
    }
    default: return lit(c, ic);
    }
  }
};

struct Compiler {
  Prog& prog;
  int emit(Inst in) {
    prog.code.push_back(in);
    return int(prog.code.size() - 1);
  }
  void gen(const Node& n) {
    switch (n.k) {
    case Node::EMPTY: break;
    case Node::LIT: {
      Inst in{CHAR};
      in.c = n.c;
      in.icase = n.icase;
      emit(in);
      break;
    }
    case Node::DOT: emit(Inst{n.dotnl ? ANY_NL : ANY}); break;
    case Node::CLS: {
      Inst in{CLASS};
      in.c = uint32_t(n.cls);
      emit(in);
      break;
    }
    case Node::ASSERT: emit(Inst{n.assert_op}); break;
    case Node::CAT:
      for (auto& k : n.kids)
        gen(k);
      break;
    case Node::CAP: {
      Inst s{SAVE};
      s.c = uint32_t(2 * n.cap);
      emit(s);
      gen(n.kids[0]);
      s.c = uint32_t(2 * n.cap + 1);
      emit(s);
      break;
    }
    case Node::ALT: {
      std::vector<int> jumps;
      for (size_t k = 0; k + 1 < n.kids.size(); ++k) {
        int sp = emit(Inst{SPLIT});
        prog.code[size_t(sp)].x = sp + 1;
        gen(n.kids[k]);
        jumps.push_back(emit(Inst{JMP}));
        prog.code[size_t(sp)].y = int(prog.code.size());
      }
      gen(n.kids.back());
      for (int j : jumps)
        prog.code[size_t(j)].x = int(prog.code.size());
      break;
    }
    case Node::REP: {
      const Node& a = n.kids[0];
      for (int k = 0; k < n.min; ++k)
        gen(a);
      auto split = [&](int body, int out) {
        Inst s{SPLIT};
        s.x = n.greedy ? body : out;
        s.y = n.greedy ? out : body;
        return s;
      };
      if (n.max < 0) { // x*: L: split body, out; body; jmp L
        int l = emit(Inst{SPLIT});
        gen(a);
        Inst j{JMP};
        j.x = l;
        emit(j);
        prog.code[size_t(l)] = split(l + 1, int(prog.code.size()));
      } else {
        std::vector<int> splits;
        for (int k = n.min; k < n.max; ++k) {
          splits.push_back(emit(Inst{SPLIT}));
          gen(a);
        }
        for (int sp : splits)
          prog.code[size_t(sp)] = split(sp + 1, int(prog.code.size()));
      }
      if (prog.code.size() > 100000)
        fail("Invalid Input Error: pattern too large - compile failed");
      break;
    }
    }
  }
};

Prog* compile_regex(std::string_view pattern, bool icase, bool dotnl, bool literal) {
  auto* prog = new Prog;
  Node root;
  int ncap = 0;
  if (literal) {
    Parser ps{pattern, 0, *prog};
    root.k = Node::CAT;
    for (size_t k = 0; k < pattern.size();)
      root.kids.push_back(ps.lit(utf8_next(pattern, k), icase));
  } else {
    Parser ps{pattern, 0, *prog};
    root = ps.alt(icase, dotnl);
    if (ps.more())
      ps.err("unexpected )");
    ncap = ps.ncap;
  }
  prog->ngroups = ncap;
  Compiler c{*prog};
  Inst s{SAVE};
  s.c = 0;
  c.emit(s);
  c.gen(root);
  s.c = 1;
  c.emit(s);
  c.emit(Inst{MATCH});
  return prog;
}

// Pike VM. caps holds 2 * (ngroups + 1) byte offsets, -1 when unset.
struct Vm {
  const Prog& prog;
  std::string_view s;
  struct Thread {
    int pc;
    std::vector<int> caps;
  };
  std::vector<uint32_t> mark;
  uint32_t gen = 0;

  bool assert_ok(Op op, size_t pos) const {
    switch (op) {
    case BOT: return pos == 0;
    case EOT: return pos == s.size();
    default: {
      bool before = false, after = false;
      if (pos > 0) {
        size_t k = pos - 1;
        while (k > 0 && utf8_cont(s[k]))
          --k;
        before = is_word(utf8_next(s, k));
      }
      if (pos < s.size()) {
        size_t k = pos;
        after = is_word(utf8_next(s, k));
      }
      return (before != after) == (op == WORDB);
    }
    }
  }

  void add(std::vector<Thread>& list, int pc, std::vector<int>& caps, size_t pos) {
    if (mark[size_t(pc)] == gen)
      return;
    mark[size_t(pc)] = gen;
    const Inst& in = prog.code[size_t(pc)];
    switch (in.op) {
    case JMP: add(list, in.x, caps, pos); break;
    case SPLIT:
      add(list, in.x, caps, pos);
      add(list, in.y, caps, pos);
      break;
    case SAVE: {
      int old = caps[in.c];
      caps[in.c] = int(pos);
      add(list, pc + 1, caps, pos);
      caps[in.c] = old;
      break;
    }
    case BOT:
    case EOT:
    case WORDB:
    case NWORDB:
      if (assert_ok(in.op, pos))
        add(list, pc + 1, caps, pos);
      break;
    default: list.push_back(Thread{pc, caps});
    }
  }

  bool step_ok(const Inst& in, uint32_t c) const {
    switch (in.op) {
    case CHAR: return (in.icase ? cp_lower(c) : c) == in.c;
    case ANY: return c != '\n';
    case ANY_NL: return true;
    case CLASS: {
      const Class& k = prog.classes[in.c];
      return k.has(c) != k.neg;
    }
    default: return false;
    }
  }

  // Searches s from `start`; with `anchored` the match must begin at
  // `start`, with `full` it must also end at the end of s.
  bool run(size_t start, bool anchored, bool full, std::vector<int>& out) {
    size_t ncaps = size_t(2 * (prog.ngroups + 1));
    mark.assign(prog.code.size(), 0);
    std::vector<Thread> clist, nlist;
    std::vector<int> init(ncaps, -1);
    bool matched = false;
    ++gen;
    add(clist, 0, init, start);
    for (size_t pos = start;;) {
      size_t next = pos;
      uint32_t c = pos < s.size() ? utf8_next(s, next) : 0;
      ++gen;
      nlist.clear();
      for (auto& t : clist) {
        const Inst& in = prog.code[size_t(t.pc)];
        if (in.op == MATCH) {
          if (full && pos != s.size())
            continue;
          out = t.caps;
          matched = true;
          break; // lower-priority threads lose
        }
        if (pos < s.size() && step_ok(in, c))
          add(nlist, t.pc + 1, t.caps, next);
      }
      if (pos >= s.size())
        break;
      pos = next;
      // A new attempt starting here, at the lowest priority.
      if (!matched && !anchored)
        add(nlist, 0, init, pos);
      std::swap(clist, nlist);
      if (clist.empty() && (matched || anchored))
        break;
    }
    return matched;
  }
};

} // namespace

const void* RegexCache::get(std::string_view p, std::string_view o) {
  if (re && p == pattern && o == options)
    return re;
  bool icase = false, dotnl = false, literal = false;
  global = false;
  for (char c : o) {
    switch (c) {
    case 'i': icase = true; break;
    case 'c': icase = false; break;
    case 'g': global = true; break;
    case 's': dotnl = true; break;
    case 'l': literal = true; break;
    case 'n': case 'p': case 'm': dotnl = false; break;
    default: fail(std::string("Invalid Input Error: Unrecognized Regex option ") + c);
    }
  }
  Prog* prog = compile_regex(p, icase, dotnl, literal);
  delete static_cast<Prog*>(re);
  re = prog;
  pattern = std::string(p);
  options = std::string(o);
  return re;
}

bool regex_search(const void* re, std::string_view s) {
  std::vector<int> caps;
  return Vm{*static_cast<const Prog*>(re), s}.run(0, false, false, caps);
}

bool regex_full(const void* re, std::string_view s) {
  std::vector<int> caps;
  return Vm{*static_cast<const Prog*>(re), s}.run(0, true, true, caps);
}

// RE2::Replace / RE2::GlobalReplace, with \0 .. \9 and \\ in `rep`.
std::string regex_replace(const void* re, std::string_view s, std::string_view rep, bool global) {
  Vm vm{*static_cast<const Prog*>(re), s};
  std::string out;
  std::vector<int> m;
  size_t p = 0;
  long lastend = -1;
  int count = 0;
  auto rewrite = [&]() {
    for (size_t i = 0; i < rep.size(); ++i) {
      if (rep[i] == '\\' && i + 1 < rep.size()) {
        char c = rep[++i];
        if (c >= '0' && c <= '9') {
          size_t g = size_t(c - '0');
          if (2 * g + 1 < m.size() && m[2 * g] >= 0)
            out.append(s.substr(size_t(m[2 * g]), size_t(m[2 * g + 1] - m[2 * g])));
          else if (2 * g + 1 >= m.size())
            fail("Invalid Input Error: invalid rewrite pattern: " + std::string(rep));
        } else if (c == '\\') {
          out.push_back('\\');
        } else {
          fail("Invalid Input Error: invalid rewrite pattern: " + std::string(rep));
        }
      } else {
        out.push_back(rep[i]);
      }
    }
  };
  while (p <= s.size()) {
    if (!vm.run(p, false, false, m))
      break;
    size_t b = size_t(m[0]), e = size_t(m[1]);
    out.append(s.substr(p, b - p));
    if (b == e && long(b) == lastend) {
      // No empty match right where the last one ended: copy one character.
      if (b < s.size()) {
        size_t k = b;
        utf8_next(s, k);
        out.append(s.substr(b, k - b));
        p = k;
      } else {
        p = b + 1;
      }
      continue;
    }
    rewrite();
    p = e;
    lastend = long(e);
    ++count;
    if (!global)
      break;
  }
  if (count == 0)
    return std::string(s);
  if (p < s.size())
    out.append(s.substr(p));
  return out;
}

std::string regex_extract(const void* re, std::string_view s, int64_t group) {
  const Prog& prog = *static_cast<const Prog*>(re);
  if (group < 0)
    fail("Invalid Input Error: Group index must be non-negative");
  std::vector<int> m;
  if (group > prog.ngroups || !Vm{prog, s}.run(0, false, false, m))
    return std::string();
  size_t g = size_t(group);
  if (m[2 * g] < 0)
    return std::string();
  return std::string(s.substr(size_t(m[2 * g]), size_t(m[2 * g + 1] - m[2 * g])));
}

List<std::optional<std::string>> regex_split(const void* re, std::string_view s) {
  Vm vm{*static_cast<const Prog*>(re), s};
  List<std::optional<std::string>> out;
  std::vector<int> m;
  size_t p = 0, piece = 0;
  while (p <= s.size()) {
    if (!vm.run(p, false, false, m))
      break;
    size_t b = size_t(m[0]), e = size_t(m[1]);
    if (b == e) {
      // An empty match splits nothing: move on one character.
      if (b >= s.size())
        break;
      size_t k = b;
      utf8_next(s, k);
      p = k;
      continue;
    }
    out.v.emplace_back(std::string(s.substr(piece, b - piece)));
    piece = p = e;
  }
  out.v.emplace_back(std::string(s.substr(piece)));
  return out;
}

List<std::optional<std::string>> string_split_f::operator()(std::string_view s, std::string_view sep) const {
  List<std::optional<std::string>> out;
  if (sep.empty()) {
    // Each character (UTF-8 code point) on its own.
    for (size_t i = 0; i < s.size();) {
      size_t k = i;
      utf8_next(s, k);
      out.v.emplace_back(std::string(s.substr(i, k - i)));
      i = k;
    }
    if (s.empty())
      out.v.emplace_back(std::string());
    return out;
  }
  size_t p = 0;
  for (;;) {
    size_t q = s.find(sep, p);
    if (q == std::string_view::npos) {
      out.v.emplace_back(std::string(s.substr(p)));
      return out;
    }
    out.v.emplace_back(std::string(s.substr(p, q - p)));
    p = q + sep.size();
  }
}

std::optional<std::string> list_extract_f::operator()(std::string_view s, int64_t i) const {
  // A string's i-th character (code point), '' outside.
  std::vector<size_t> at;
  for (size_t k = 0; k < s.size();) {
    at.push_back(k);
    utf8_next(s, k);
  }
  int64_t n = int64_t(at.size());
  if (i < 0)
    i += n + 1;
  if (i < 1 || i > n)
    return std::string();
  size_t b = at[size_t(i - 1)], e = size_t(i) < at.size() ? at[size_t(i)] : s.size();
  return std::string(s.substr(b, e - b));
}

std::string list_slice_f::operator()(std::string_view s, int64_t b, int64_t e) const {
  std::vector<size_t> at;
  for (size_t k = 0; k < s.size();) {
    at.push_back(k);
    utf8_next(s, k);
  }
  int64_t n = int64_t(at.size());
  if (b < 0)
    b += n + 1;
  if (e < 0)
    e += n + 1;
  b = std::max<int64_t>(b, 1);
  e = std::min(e, n);
  if (b > e)
    return std::string();
  size_t from = at[size_t(b - 1)], to = size_t(e) < at.size() ? at[size_t(e)] : s.size();
  return std::string(s.substr(from, to - from));
}

// ----------------------------------------------------------- format / printf

static std::string fmt_int(__int128 v, int base, bool upper) {
  bool neg = v < 0;
  unsigned __int128 u = neg ? -(unsigned __int128)v : (unsigned __int128)v;
  const char* d = upper ? "0123456789ABCDEF" : "0123456789abcdef";
  std::string r;
  do {
    r.push_back(d[int(u % unsigned(base))]);
    u /= unsigned(base);
  } while (u);
  if (neg)
    r.push_back('-');
  return std::string(r.rbegin(), r.rend());
}

static std::string group_thousands(const std::string& digits) {
  size_t start = digits[0] == '-' ? 1 : 0;
  size_t end = digits.find('.');
  if (end == std::string::npos)
    end = digits.size();
  std::string r = digits.substr(0, start);
  for (size_t i = start; i < end; ++i) {
    if (i > start && (end - i) % 3 == 0)
      r.push_back(',');
    r.push_back(digits[i]);
  }
  return r + digits.substr(end);
}

// The shortest representation that round-trips (fmtlib's `{}` for doubles).
static std::string fmt_shortest(double d) {
  char b[64];
  auto r = std::to_chars(b, b + sizeof b, d);
  return std::string(b, r.ptr);
}

std::string format_fmt(std::string_view f, const std::vector<FmtArg>& args) {
  std::string out;
  size_t next = 0;
  for (size_t i = 0; i < f.size(); ++i) {
    char c = f[i];
    if (c == '}' && i + 1 < f.size() && f[i + 1] == '}') {
      out.push_back('}');
      ++i;
      continue;
    }
    if (c != '{') {
      out.push_back(c);
      continue;
    }
    if (i + 1 < f.size() && f[i + 1] == '{') {
      out.push_back('{');
      ++i;
      continue;
    }
    size_t close = f.find('}', i);
    if (close == std::string_view::npos)
      fail("Invalid Input Error: invalid format string");
    std::string_view field = f.substr(i + 1, close - i - 1), spec;
    i = close;
    size_t colon = field.find(':');
    std::string_view idx = field.substr(0, colon);
    if (colon != std::string_view::npos)
      spec = field.substr(colon + 1);
    size_t ai = next++;
    if (!idx.empty()) {
      ai = 0;
      for (char d : idx)
        ai = ai * 10 + size_t(d - '0');
    }
    if (ai >= args.size())
      fail("Invalid Input Error: Argument index \"" + std::to_string(ai) + "\" out of range");
    const FmtArg& a = args[ai];
    // [[fill]align][sign][#][0][width][,][.precision][type]
    char fill = ' ', align = 0, sign = '-', type = 0;
    bool alt = false, zero = false, comma = false;
    int width = 0, prec = -1;
    size_t k = 0;
    auto is_align = [](char x) { return x == '<' || x == '>' || x == '^'; };
    if (spec.size() >= 2 && is_align(spec[1])) {
      fill = spec[0];
      align = spec[1];
      k = 2;
    } else if (!spec.empty() && is_align(spec[0])) {
      align = spec[0];
      k = 1;
    }
    if (k < spec.size() && (spec[k] == '+' || spec[k] == '-' || spec[k] == ' '))
      sign = spec[k++];
    if (k < spec.size() && spec[k] == '#') {
      alt = true;
      ++k;
    }
    if (k < spec.size() && spec[k] == '0') {
      zero = true;
      ++k;
    }
    while (k < spec.size() && std::isdigit((unsigned char)spec[k]))
      width = width * 10 + (spec[k++] - '0');
    if (k < spec.size() && spec[k] == ',') {
      comma = true;
      ++k;
    }
    if (k < spec.size() && spec[k] == '.') {
      prec = 0;
      ++k;
      while (k < spec.size() && std::isdigit((unsigned char)spec[k]))
        prec = prec * 10 + (spec[k++] - '0');
    }
    if (k < spec.size())
      type = spec[k++];
    std::string body;
    bool numeric = a.kind == FmtArg::Int || a.kind == FmtArg::Float;
    if (a.kind == FmtArg::Int && (type == 0 || type == 'd' || type == 'x' || type == 'X' ||
                                  type == 'o' || type == 'b')) {
      int base = type == 'x' || type == 'X' ? 16 : type == 'o' ? 8 : type == 'b' ? 2 : 10;
      body = fmt_int(a.i, base, type == 'X');
      if (alt && base != 10) {
        std::string pre = base == 16 ? (type == 'X' ? "0X" : "0x") : base == 8 ? "0" : "0b";
        body = body[0] == '-' ? "-" + pre + body.substr(1) : pre + body;
      }
    } else if (numeric && type != 's') {
      double d = a.kind == FmtArg::Int ? double(a.i) : a.d;
      if (type == 0 && prec < 0) {
        body = a.kind == FmtArg::Float && !a.s.empty() && a.s.find_first_of("eEn") == std::string::npos &&
                       a.s.find('.') != std::string::npos && a.s.back() != '0'
                   ? a.s
                   : fmt_shortest(d);
      } else {
        char t = type ? type : 'g';
        char sp[32], buf[512];
        std::snprintf(sp, sizeof sp, "%%%s.%d%c", alt ? "#" : "", prec < 0 ? 6 : prec, t);
        std::snprintf(buf, sizeof buf, sp, d);
        body = buf;
      }
    } else {
      body = a.s;
      if (prec >= 0)
        body = std::string(std::string_view(body).substr(0, utf8_offset(body, prec)));
    }
    if (comma && numeric)
      body = group_thousands(body);
    if (numeric && body[0] != '-' && (sign == '+' || sign == ' '))
      body.insert(body.begin(), sign);
    int len = int(utf8_len(body));
    if (len < width) {
      int padn = width - len;
      if (zero && numeric && !align) {
        size_t at = (body[0] == '-' || body[0] == '+' || body[0] == ' ') ? 1 : 0;
        body.insert(at, size_t(padn), '0');
      } else {
        char al = align ? align : (numeric ? '>' : '<');
        int l = al == '<' ? 0 : al == '>' ? padn : padn / 2;
        std::string pl, pr;
        for (int x = 0; x < l; ++x)
          pl.push_back(fill);
        for (int x = 0; x < padn - l; ++x)
          pr.push_back(fill);
        body = pl + body + pr;
      }
    }
    out += body;
  }
  return out;
}

std::string format_printf(std::string_view f, const std::vector<FmtArg>& args) {
  std::string out;
  size_t ai = 0;
  for (size_t i = 0; i < f.size(); ++i) {
    if (f[i] != '%') {
      out.push_back(f[i]);
      continue;
    }
    if (i + 1 < f.size() && f[i + 1] == '%') {
      out.push_back('%');
      ++i;
      continue;
    }
    size_t k = i + 1;
    std::string spec = "%";
    while (k < f.size() && std::strchr("-+ #0", f[k]))
      spec.push_back(f[k++]);
    while (k < f.size() && (std::isdigit((unsigned char)f[k]) || f[k] == '.'))
      spec.push_back(f[k++]);
    while (k < f.size() && std::strchr("hlLqjzt", f[k]))
      ++k;
    if (k >= f.size())
      fail("Invalid Input Error: invalid printf format string");
    char conv = f[k];
    i = k;
    if (ai >= args.size())
      fail("Invalid Input Error: Argument index \"" + std::to_string(ai) + "\" out of range");
    const FmtArg& a = args[ai++];
    char buf[512];
    switch (conv) {
    case 'd':
    case 'i':
    case 'u':
    case 'x':
    case 'X':
    case 'o':
      spec += "ll";
      spec.push_back(conv == 'i' ? 'd' : conv);
      std::snprintf(buf, sizeof buf, spec.c_str(),
                    (long long)(a.kind == FmtArg::Float ? (long long)a.d : (long long)a.i));
      out += buf;
      break;
    case 'e':
    case 'E':
    case 'f':
    case 'F':
    case 'g':
    case 'G':
    case 'a':
    case 'A':
      spec.push_back(conv);
      std::snprintf(buf, sizeof buf, spec.c_str(), a.kind == FmtArg::Int ? double(a.i) : a.d);
      out += buf;
      break;
    case 'c':
      spec.push_back('c');
      std::snprintf(buf, sizeof buf, spec.c_str(), int(a.i));
      out += buf;
      break;
    case 's': {
      spec.push_back('s');
      std::vector<char> big(a.s.size() + 512);
      std::snprintf(big.data(), big.size(), spec.c_str(), a.s.c_str());
      out += big.data();
      break;
    }
    default:
      fail(std::string("Invalid Input Error: unsupported printf conversion %") + conv);
    }
  }
  return out;
}

} // namespace castql
