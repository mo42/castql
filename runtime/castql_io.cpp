// Parquet reading and writing for castql queries.
//
// Reading supports flat (non-nested) columns of every physical type, data
// pages v1 and v2, dictionaries, the PLAIN, RLE, DELTA_BINARY_PACKED,
// DELTA_LENGTH_BYTE_ARRAY, DELTA_BYTE_ARRAY and BYTE_STREAM_SPLIT encodings,
// and the SNAPPY, LZ4_RAW and (hadoop) LZ4 codecs; GZIP, ZSTD and BROTLI use
// the system's zlib, libzstd and libbrotlidec, loaded when first needed.
//
// Writing produces PLAIN, uncompressed pages: the output of one query is
// read by the next one, and decoding plain values is the fastest.

#include "castql_runtime.hpp"
#include <dlfcn.h>
#include <deque>
#include <map>
#include <mutex>
#include <fcntl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

namespace castql {

namespace {

[[noreturn]] void corrupt(const std::string& path, const std::string& what) {
  fail(path + ": invalid Parquet file (" + what + ")");
}

// ------------------------------------------------------ Thrift compact input

struct TIn {
  const uint8_t* p;
  const uint8_t* end;
  const std::string* path;

  [[noreturn]] void bad() const { corrupt(*path, "corrupt metadata"); }
  uint8_t byte() {
    if (p >= end)
      bad();
    return *p++;
  }
  uint64_t varint() {
    uint64_t v = 0;
    for (int s = 0; s < 64; s += 7) {
      uint8_t b = byte();
      v |= uint64_t(b & 0x7f) << s;
      if (!(b & 0x80))
        return v;
    }
    bad();
  }
  int64_t zz() {
    uint64_t v = varint();
    return int64_t(v >> 1) ^ -int64_t(v & 1);
  }
  int32_t i32() { return int32_t(zz()); }
  std::string_view bin() {
    uint64_t n = varint();
    if (n > uint64_t(end - p))
      bad();
    std::string_view s(reinterpret_cast<const char*>(p), n);
    p += n;
    return s;
  }
  // The next field's header; false at the end of the struct.
  bool field(int16_t& id, uint8_t& type) {
    uint8_t b = byte();
    if (b == 0)
      return false;
    type = b & 0x0f;
    int d = b >> 4;
    id = d ? int16_t(id + d) : int16_t(zz());
    return true;
  }
  size_t list(uint8_t& et) {
    uint8_t b = byte();
    et = b & 0x0f;
    size_t n = b >> 4;
    if (n == 15)
      n = varint();
    if (n > size_t(end - p))
      bad();
    return n;
  }
  bool boolean(uint8_t type) { return type == 1; }
  void skip(uint8_t type, int depth = 0) {
    if (depth > 64)
      bad();
    switch (type) {
    case 1:
    case 2:
      return;
    case 3:
      byte();
      return;
    case 4:
    case 5:
    case 6:
      varint();
      return;
    case 7:
      if (end - p < 8)
        bad();
      p += 8;
      return;
    case 8:
      bin();
      return;
    case 9:
    case 10: {
      uint8_t et;
      size_t n = list(et);
      for (size_t i = 0; i < n; ++i)
        elem(et, depth + 1);
      return;
    }
    case 11: {
      size_t n = varint();
      if (n == 0)
        return;
      uint8_t kv = byte();
      for (size_t i = 0; i < n; ++i) {
        elem(kv >> 4, depth + 1);
        elem(kv & 15, depth + 1);
      }
      return;
    }
    case 12: {
      int16_t id = 0;
      uint8_t t;
      while (field(id, t))
        skip(t, depth + 1);
      return;
    }
    default:
      bad();
    }
  }
  // Booleans inside collections take a byte.
  void elem(uint8_t type, int depth) {
    if (type == 1 || type == 2)
      byte();
    else
      skip(type, depth);
  }
  // Calls f(id, type) for each field of a struct; f returns whether it
  // consumed the value (otherwise it is skipped).
  template <class F> void each(F f) {
    int16_t id = 0;
    uint8_t t;
    while (field(id, t))
      if (!f(id, t))
        skip(t);
  }
};

// ----------------------------------------------------- Thrift compact output

struct TOut {
  std::string s;
  std::vector<int16_t> last{0};

  void varint(uint64_t v) {
    while (v >= 0x80) {
      s.push_back(char(v | 0x80));
      v >>= 7;
    }
    s.push_back(char(v));
  }
  void zz(int64_t v) { varint((uint64_t(v) << 1) ^ uint64_t(v >> 63)); }
  void fh(int16_t id, uint8_t t) {
    int d = id - last.back();
    if (d > 0 && d <= 15) {
      s.push_back(char((d << 4) | t));
    } else {
      s.push_back(char(t));
      zz(id);
    }
    last.back() = id;
  }
  void i32(int16_t id, int64_t v) {
    fh(id, 5);
    zz(v);
  }
  void i64(int16_t id, int64_t v) {
    fh(id, 6);
    zz(v);
  }
  void boolean(int16_t id, bool v) { fh(id, v ? 1 : 2); }
  void str(int16_t id, std::string_view v) {
    fh(id, 8);
    varint(v.size());
    s.append(v);
  }
  void begin(int16_t id) {
    fh(id, 12);
    last.push_back(0);
  }
  // A struct element of a list.
  void begin() { last.push_back(0); }
  void end() {
    s.push_back(0);
    last.pop_back();
  }
  void list(int16_t id, uint8_t et, size_t n) {
    fh(id, 9);
    if (n < 15) {
      s.push_back(char((n << 4) | et));
    } else {
      s.push_back(char(0xf0 | et));
      varint(n);
    }
  }
};

// ----------------------------------------------------------- decompression

bool snappy(const uint8_t* s, size_t n, uint8_t* d, size_t un) {
  const uint8_t* e = s + n;
  uint64_t len = 0;
  for (int sh = 0;; sh += 7) {
    if (s >= e || sh > 35)
      return false;
    uint8_t b = *s++;
    len |= uint64_t(b & 0x7f) << sh;
    if (!(b & 0x80))
      break;
  }
  if (len != un)
    return false;
  size_t o = 0;
  while (s < e) {
    uint8_t t = *s++;
    size_t L, off;
    switch (t & 3) {
    case 0: {
      L = t >> 2;
      if (L >= 60) {
        size_t k = L - 59;
        if (size_t(e - s) < k)
          return false;
        L = 0;
        for (size_t j = 0; j < k; ++j)
          L |= size_t(s[j]) << (8 * j);
        s += k;
      }
      L += 1;
      if (size_t(e - s) < L || un - o < L)
        return false;
      std::memcpy(d + o, s, L);
      s += L;
      o += L;
      continue;
    }
    case 1:
      if (s >= e)
        return false;
      L = 4 + ((t >> 2) & 7);
      off = (size_t(t >> 5) << 8) | *s++;
      break;
    case 2:
      if (e - s < 2)
        return false;
      L = (t >> 2) + 1;
      off = size_t(s[0]) | size_t(s[1]) << 8;
      s += 2;
      break;
    default:
      if (e - s < 4)
        return false;
      L = (t >> 2) + 1;
      off = size_t(s[0]) | size_t(s[1]) << 8 | size_t(s[2]) << 16 | size_t(s[3]) << 24;
      s += 4;
      break;
    }
    if (off == 0 || off > o || un - o < L)
      return false;
    if (off >= L) {
      std::memcpy(d + o, d + o - off, L);
    } else {
      for (size_t j = 0; j < L; ++j)
        d[o + j] = d[o + j - off];
    }
    o += L;
  }
  return o == un;
}

// An LZ4 block; returns the decompressed size or SIZE_MAX.
size_t lz4_block(const uint8_t* s, size_t n, uint8_t* d, size_t cap) {
  const uint8_t* e = s + n;
  size_t o = 0;
  auto more = [&](size_t& L) {
    uint8_t b;
    do {
      if (s >= e)
        return false;
      b = *s++;
      L += b;
    } while (b == 255);
    return true;
  };
  while (s < e) {
    uint8_t tok = *s++;
    size_t L = tok >> 4;
    if (L == 15 && !more(L))
      return SIZE_MAX;
    if (size_t(e - s) < L || cap - o < L)
      return SIZE_MAX;
    std::memcpy(d + o, s, L);
    s += L;
    o += L;
    if (s >= e)
      break;
    if (e - s < 2)
      return SIZE_MAX;
    size_t off = size_t(s[0]) | size_t(s[1]) << 8;
    s += 2;
    size_t M = tok & 15;
    if (M == 15 && !more(M))
      return SIZE_MAX;
    M += 4;
    if (off == 0 || off > o || cap - o < M)
      return SIZE_MAX;
    for (size_t j = 0; j < M; ++j)
      d[o + j] = d[o + j - off];
    o += M;
  }
  return o;
}

// Hadoop-framed LZ4 (the Parquet LZ4 codec): blocks of [big-endian
// uncompressed size, compressed size, LZ4 block]. Some writers emit a plain
// block instead.
bool lz4_hadoop(const uint8_t* s, size_t n, uint8_t* d, size_t un) {
  auto be32 = [](const uint8_t* p) {
    return size_t(p[0]) << 24 | size_t(p[1]) << 16 | size_t(p[2]) << 8 | size_t(p[3]);
  };
  const uint8_t* p = s;
  const uint8_t* e = s + n;
  size_t o = 0;
  bool framed = true;
  while (p < e) {
    if (e - p < 8) {
      framed = false;
      break;
    }
    size_t bu = be32(p), bc = be32(p + 4);
    p += 8;
    if (bc > size_t(e - p) || bu > un - o || lz4_block(p, bc, d + o, bu) != bu) {
      framed = false;
      break;
    }
    p += bc;
    o += bu;
  }
  if (framed && o == un)
    return true;
  return lz4_block(s, n, d, un) == un;
}

void* load_lib(std::initializer_list<const char*> names) {
  for (const char* n : names)
    if (void* h = ::dlopen(n, RTLD_NOW | RTLD_LOCAL))
      return h;
  return nullptr;
}

// libsqlite3's functions.
struct Sqlite3 {
  int (*open)(const char*, void**, int, const char*);
  int (*prepare)(void*, const char*, int, void**, const char**);
  int (*step)(void*);
  int (*finalize)(void*);
  int (*close)(void*);
  const char* (*errmsg)(void*);
  int (*count)(void*);
  const char* (*name)(void*, int);
  int (*type)(void*, int);
  long long (*int64)(void*, int);
  double (*real)(void*, int);
  const unsigned char* (*text)(void*, int);
  int (*bytes)(void*, int);
};

const Sqlite3& sqlite3() {
  static const Sqlite3 api = [] {
    void* h = load_lib({"libsqlite3.so.0", "libsqlite3.so", "libsqlite3.0.dylib", "libsqlite3.dylib"});
    if (!h)
      fail("reading SQLite databases needs libsqlite3, which is not installed");
    Sqlite3 a;
    auto sym = [&](auto& f, const char* n) {
      f = reinterpret_cast<std::remove_reference_t<decltype(f)>>(::dlsym(h, n));
      if (!f)
        fail(std::string("libsqlite3 has no ") + n);
    };
    sym(a.open, "sqlite3_open_v2");
    sym(a.prepare, "sqlite3_prepare_v2");
    sym(a.step, "sqlite3_step");
    sym(a.finalize, "sqlite3_finalize");
    sym(a.close, "sqlite3_close");
    sym(a.errmsg, "sqlite3_errmsg");
    sym(a.count, "sqlite3_column_count");
    sym(a.name, "sqlite3_column_name");
    sym(a.type, "sqlite3_column_type");
    sym(a.int64, "sqlite3_column_int64");
    sym(a.real, "sqlite3_column_double");
    sym(a.text, "sqlite3_column_text");
    sym(a.bytes, "sqlite3_column_bytes");
    return a;
  }();
  return api;
}

bool zstd(const uint8_t* s, size_t n, uint8_t* d, size_t un, const std::string& path) {
  using Dec = size_t (*)(void*, size_t, const void*, size_t);
  using IsErr = unsigned (*)(size_t);
  static void* lib = load_lib({"libzstd.so.1", "libzstd.so", "libzstd.1.dylib", "libzstd.dylib"});
  if (!lib)
    fail(path + ": reading ZSTD-compressed Parquet needs libzstd, which was not found");
  static auto dec = reinterpret_cast<Dec>(::dlsym(lib, "ZSTD_decompress"));
  static auto is_err = reinterpret_cast<IsErr>(::dlsym(lib, "ZSTD_isError"));
  if (!dec || !is_err)
    fail(path + ": libzstd lacks ZSTD_decompress");
  size_t r = dec(d, un, s, n);
  return !is_err(r) && r == un;
}

// zlib's z_stream.
struct ZStream {
  const uint8_t* next_in;
  unsigned avail_in;
  unsigned long total_in;
  uint8_t* next_out;
  unsigned avail_out;
  unsigned long total_out;
  const char* msg;
  void* state;
  void* zalloc;
  void* zfree;
  void* opaque;
  int data_type;
  unsigned long adler;
  unsigned long reserved;
};

bool gzip(const uint8_t* s, size_t n, uint8_t* d, size_t un, const std::string& path, int window = 15 + 32) {
  using Init = int (*)(ZStream*, int, const char*, int);
  using Inflate = int (*)(ZStream*, int);
  static void* lib = load_lib({"libz.so.1", "libz.so", "libz.1.dylib", "libz.dylib"});
  if (!lib)
    fail(path + ": decompressing needs zlib, which was not found");
  static auto init = reinterpret_cast<Init>(::dlsym(lib, "inflateInit2_"));
  static auto inflate = reinterpret_cast<Inflate>(::dlsym(lib, "inflate"));
  static auto finish = reinterpret_cast<int (*)(ZStream*)>(::dlsym(lib, "inflateEnd"));
  if (!init || !inflate || !finish)
    fail(path + ": zlib lacks inflate");
  ZStream z{};
  // 15 + 32: a zlib or gzip header, detected automatically.
  if (init(&z, window, "1.2.13", int(sizeof(ZStream))) != 0)
    return false;
  z.next_in = s;
  z.avail_in = unsigned(n);
  z.next_out = d;
  z.avail_out = unsigned(un);
  int r = inflate(&z, 4 /* Z_FINISH */);
  size_t got = z.total_out;
  finish(&z);
  return r == 1 /* Z_STREAM_END */ && got == un;
}

// Streams `path` through a decompressor into an anonymous file.
std::string decompress_into_anon(const std::string& path, const std::string& kind) {
  int in = ::open(path.c_str(), O_RDONLY);
  if (in < 0)
    fail("cannot open " + path);
  std::string src;
  char buf[1 << 16];
  ssize_t n;
  while ((n = ::read(in, buf, sizeof buf)) > 0)
    src.append(buf, size_t(n));
  ::close(in);
  int out = anon_file("castql-decompressed");
  if (out < 0)
    fail("cannot create a temporary file to decompress " + path);
  std::vector<uint8_t> chunk(size_t(1) << 20);
  auto put = [&](size_t len) {
    const uint8_t* p = chunk.data();
    while (len > 0) {
      ssize_t w = ::write(out, p, len);
      if (w <= 0)
        fail("cannot write a temporary file to decompress " + path);
      p += w;
      len -= size_t(w);
    }
  };
  const auto* s = reinterpret_cast<const uint8_t*>(src.data());
  if (kind == "gzip") {
    using Init = int (*)(ZStream*, int, const char*, int);
    using Inflate = int (*)(ZStream*, int);
    void* lib = load_lib({"libz.so.1", "libz.so", "libz.1.dylib", "libz.dylib"});
    if (!lib)
      fail(path + ": decompressing needs zlib, which was not found");
    auto init = reinterpret_cast<Init>(::dlsym(lib, "inflateInit2_"));
    auto inflate = reinterpret_cast<Inflate>(::dlsym(lib, "inflate"));
    auto reset = reinterpret_cast<int (*)(ZStream*)>(::dlsym(lib, "inflateReset"));
    auto finish = reinterpret_cast<int (*)(ZStream*)>(::dlsym(lib, "inflateEnd"));
    if (!init || !inflate || !reset || !finish)
      fail(path + ": zlib lacks inflate");
    ZStream z{};
    if (init(&z, 15 + 32, "1.2.13", int(sizeof(ZStream))) != 0)
      fail(path + ": cannot start zlib");
    z.next_in = s;
    z.avail_in = unsigned(src.size());
    for (;;) {
      z.next_out = chunk.data();
      z.avail_out = unsigned(chunk.size());
      int r = inflate(&z, 0);
      put(chunk.size() - z.avail_out);
      if (r == 1 /* Z_STREAM_END */) {
        // Concatenated gzip members.
        if (z.avail_in == 0)
          break;
        reset(&z);
      } else if (r != 0 && !(r == -5 /* Z_BUF_ERROR */ && z.avail_out != 0 && z.avail_in != 0)) {
        finish(&z);
        fail(path + ": corrupt gzip data");
      } else if (z.avail_in == 0 && z.avail_out != 0) {
        finish(&z);
        fail(path + ": truncated gzip data");
      }
    }
    finish(&z);
  } else if (kind == "zstd") {
    struct InBuf {
      const void* src;
      size_t size, pos;
    };
    struct OutBuf {
      void* dst;
      size_t size, pos;
    };
    void* lib = load_lib({"libzstd.so.1", "libzstd.so", "libzstd.1.dylib", "libzstd.dylib"});
    if (!lib)
      fail(path + ": decompressing needs libzstd, which was not found");
    auto create = reinterpret_cast<void* (*)()>(::dlsym(lib, "ZSTD_createDStream"));
    auto stream = reinterpret_cast<size_t (*)(void*, OutBuf*, InBuf*)>(::dlsym(lib, "ZSTD_decompressStream"));
    auto free_ds = reinterpret_cast<size_t (*)(void*)>(::dlsym(lib, "ZSTD_freeDStream"));
    auto is_err = reinterpret_cast<unsigned (*)(size_t)>(::dlsym(lib, "ZSTD_isError"));
    if (!create || !stream || !free_ds || !is_err)
      fail(path + ": libzstd lacks streaming decompression");
    void* ds = create();
    InBuf ib{s, src.size(), 0};
    size_t last = 0;
    for (;;) {
      OutBuf ob{chunk.data(), chunk.size(), 0};
      last = stream(ds, &ob, &ib);
      if (is_err(last)) {
        free_ds(ds);
        fail(path + ": corrupt zstd data");
      }
      put(ob.pos);
      // All input read and the output not full: everything is flushed.
      if (ib.pos >= ib.size && ob.pos < ob.size)
        break;
    }
    free_ds(ds);
    if (last != 0)
      fail(path + ": truncated zstd data");
  } else {
    fail("unknown compression '" + kind + "' (gzip, zstd, none)");
  }
  return fd_path(out);
}

bool brotli(const uint8_t* s, size_t n, uint8_t* d, size_t un, const std::string& path) {
  using Dec = int (*)(size_t, const uint8_t*, size_t*, uint8_t*);
  static void* lib =
      load_lib({"libbrotlidec.so.1", "libbrotlidec.so", "libbrotlidec.1.dylib", "libbrotlidec.dylib"});
  if (!lib)
    fail(path + ": reading BROTLI-compressed Parquet needs libbrotlidec, which was not found");
  static auto dec = reinterpret_cast<Dec>(::dlsym(lib, "BrotliDecoderDecompress"));
  if (!dec)
    fail(path + ": libbrotlidec lacks BrotliDecoderDecompress");
  size_t out = un;
  return dec(n, s, &out, d) == 1 && out == un;
}

// ------------------------------------------------------------- metadata

struct SchemaEl {
  std::string name;
  int32_t type = -1, type_len = 0, rep = 0, children = 0, conv = -1, scale = 0, precision = 0;
  // LogicalType: the union's field id (0: none) and its parameters.
  int logical = 0, unit = 2, bits = 0;
  bool is_signed = true;
};

struct Chunk {
  int32_t type = 0, codec = 0;
  int64_t num_values = 0, data_off = 0, dict_off = -1, size = 0;
};

struct Group {
  int64_t rows = 0;
  std::vector<Chunk> cols;
};

struct Leaf {
  SchemaEl el;
  std::string top; // the top-level column it belongs to
  bool nested = false;
};

struct PageHeader {
  int32_t type = -1, usize = 0, csize = 0, num_values = 0, encoding = 0;
  int32_t def_len = 0, rep_len = 0;
  bool compressed = true;
};

int parse_unit(TIn& in) {
  int u = 2;
  in.each([&](int16_t id, uint8_t t) {
    u = id;
    in.skip(t);
    return true;
  });
  return u;
}

SchemaEl parse_schema_el(TIn& in) {
  SchemaEl e;
  in.each([&](int16_t id, uint8_t t) {
    switch (id) {
    case 1:
      e.type = in.i32();
      return true;
    case 2:
      e.type_len = in.i32();
      return true;
    case 3:
      e.rep = in.i32();
      return true;
    case 4:
      e.name = std::string(in.bin());
      return true;
    case 5:
      e.children = in.i32();
      return true;
    case 6:
      e.conv = in.i32();
      return true;
    case 7:
      e.scale = in.i32();
      return true;
    case 8:
      e.precision = in.i32();
      return true;
    case 10:
      in.each([&](int16_t lid, uint8_t lt) {
        e.logical = lid;
        if (lt != 12)
          return false;
        in.each([&](int16_t fid, uint8_t ft) {
          if (lid == 5 && fid == 1)
            e.scale = in.i32();
          else if (lid == 5 && fid == 2)
            e.precision = in.i32();
          else if ((lid == 7 || lid == 8) && fid == 2)
            e.unit = parse_unit(in);
          else if (lid == 10 && fid == 1)
            e.bits = int8_t(in.byte());
          else if (lid == 10 && fid == 2)
            e.is_signed = in.boolean(ft);
          else
            return false;
          return true;
        });
        return true;
      });
      return true;
    default:
      (void)t;
      return false;
    }
  });
  return e;
}

Chunk parse_chunk(TIn& in, const std::string& path) {
  Chunk c;
  in.each([&](int16_t id, uint8_t t) {
    if (id == 1 && t == 8) {
      if (!in.bin().empty())
        fail(path + ": Parquet column chunks in other files are not supported");
      return true;
    }
    if (id == 8 || id == 9)
      fail(path + ": encrypted Parquet files are not supported");
    if (id != 3)
      return false;
    in.each([&](int16_t mid, uint8_t) {
      switch (mid) {
      case 1:
        c.type = in.i32();
        return true;
      case 4:
        c.codec = in.i32();
        return true;
      case 5:
        c.num_values = in.zz();
        return true;
      case 7:
        c.size = in.zz();
        return true;
      case 9:
        c.data_off = in.zz();
        return true;
      case 11:
        c.dict_off = in.zz();
        return true;
      default:
        return false;
      }
    });
    return true;
  });
  return c;
}

PageHeader parse_page_header(TIn& in) {
  PageHeader h;
  in.each([&](int16_t id, uint8_t t) {
    switch (id) {
    case 1:
      h.type = in.i32();
      return true;
    case 2:
      h.usize = in.i32();
      return true;
    case 3:
      h.csize = in.i32();
      return true;
    case 5: // DataPageHeader
    case 7: // DictionaryPageHeader
      in.each([&](int16_t fid, uint8_t) {
        if (fid == 1)
          h.num_values = in.i32();
        else if (fid == 2)
          h.encoding = in.i32();
        else
          return false;
        return true;
      });
      return true;
    case 8: // DataPageHeaderV2
      in.each([&](int16_t fid, uint8_t ft) {
        switch (fid) {
        case 1:
          h.num_values = in.i32();
          return true;
        case 4:
          h.encoding = in.i32();
          return true;
        case 5:
          h.def_len = in.i32();
          return true;
        case 6:
          h.rep_len = in.i32();
          return true;
        case 7:
          h.compressed = in.boolean(ft);
          return true;
        default:
          return false;
        }
      });
      return true;
    default:
      (void)t;
      return false;
    }
  });
  return h;
}

// --------------------------------------------------------------- decoding

uint64_t read_varint(const uint8_t*& p, const uint8_t* e, const std::string& path) {
  uint64_t v = 0;
  for (int s = 0; s < 64; s += 7) {
    if (p >= e)
      corrupt(path, "truncated page");
    uint8_t b = *p++;
    v |= uint64_t(b & 0x7f) << s;
    if (!(b & 0x80))
      return v;
  }
  corrupt(path, "bad varint");
}

int64_t read_zz(const uint8_t*& p, const uint8_t* e, const std::string& path) {
  uint64_t v = read_varint(p, e, path);
  return int64_t(v >> 1) ^ -int64_t(v & 1);
}

// Value `j` of `w`-bit little-endian packed values starting at p (avail
// bytes); bits past the end read as zero.
inline uint64_t unpack_one(const uint8_t* p, size_t avail, int w, size_t j) {
  if (w == 0)
    return 0;
  size_t bit = j * size_t(w);
  size_t byte = bit >> 3;
  int sh = int(bit & 7);
  uint8_t buf[16] = {};
  size_t need = (sh + w + 7) / 8;
  if (byte < avail)
    std::memcpy(buf, p + byte, std::min(need, avail - byte));
  unsigned __int128 v;
  std::memcpy(&v, buf, 16);
  v >>= sh;
  return w == 64 ? uint64_t(v) : uint64_t(v) & ((uint64_t(1) << w) - 1);
}

// Unpacks `count` w-bit values (w <= 32) from p into out (fast path for the
// common bit widths of levels and dictionary indices).
template <class O> void unpack(const uint8_t* p, size_t avail, int w, size_t count, O* out) {
  if (w == 0) {
    for (size_t j = 0; j < count; ++j)
      out[j] = 0;
    return;
  }
  // Values whose 8-byte load stays in bounds.
  size_t safe = avail > 8 ? std::min(count, (avail - 8) * 8 / size_t(w)) : 0;
  uint64_t mask = (uint64_t(1) << w) - 1;
  for (size_t j = 0; j < safe; ++j) {
    size_t bit = j * size_t(w);
    uint64_t v;
    std::memcpy(&v, p + (bit >> 3), 8);
    out[j] = O((v >> (bit & 7)) & mask);
  }
  for (size_t j = safe; j < count; ++j)
    out[j] = O(unpack_one(p, avail, w, j));
}

// RLE / bit-packed hybrid values (levels, dictionary indices, booleans).
template <class O>
void rle_hybrid(const uint8_t* p, const uint8_t* e, int w, size_t n, O* out, const std::string& path) {
  if (w > 32)
    corrupt(path, "bit width over 32");
  size_t i = 0;
  size_t vb = (size_t(w) + 7) / 8;
  while (i < n) {
    uint64_t h = read_varint(p, e, path);
    if (h & 1) {
      size_t cnt = size_t(h >> 1) * 8;
      size_t bytes = size_t(h >> 1) * size_t(w);
      size_t avail = std::min(bytes, size_t(e - p));
      size_t take = std::min(cnt, n - i);
      unpack(p, avail, w, take, out + i);
      i += take;
      p += avail;
    } else {
      size_t cnt = size_t(h >> 1);
      if (size_t(e - p) < vb)
        corrupt(path, "truncated RLE run");
      uint64_t v = 0;
      for (size_t k = 0; k < vb; ++k)
        v |= uint64_t(p[k]) << (8 * k);
      p += vb;
      size_t take = std::min(cnt, n - i);
      if (cnt == 0)
        corrupt(path, "empty RLE run");
      std::fill(out + i, out + i + take, O(v));
      i += take;
    }
  }
}

// DELTA_BINARY_PACKED: decodes up to n values into out (if not null);
// returns the end of the encoded data.
const uint8_t* delta_bp(const uint8_t* p, const uint8_t* e, size_t n, int64_t* out,
                        const std::string& path) {
  uint64_t block = read_varint(p, e, path);
  uint64_t mbs = read_varint(p, e, path);
  uint64_t total = read_varint(p, e, path);
  int64_t first = read_zz(p, e, path);
  if (block == 0 || mbs == 0 || block % mbs || (block / mbs) % 8 || block > (1 << 20))
    corrupt(path, "bad DELTA_BINARY_PACKED header");
  if (total < n)
    corrupt(path, "too few DELTA_BINARY_PACKED values");
  size_t per = block / mbs;
  if (total == 0)
    return p;
  uint64_t v = uint64_t(first);
  size_t i = 0;
  if (out && i < n)
    out[i] = int64_t(v);
  ++i;
  uint64_t left = total - 1;
  std::vector<uint8_t> widths(mbs);
  while (left > 0) {
    uint64_t mind = uint64_t(read_zz(p, e, path));
    if (uint64_t(e - p) < mbs)
      corrupt(path, "truncated DELTA_BINARY_PACKED block");
    std::memcpy(widths.data(), p, mbs);
    p += mbs;
    for (size_t m = 0; m < mbs && left > 0; ++m) {
      int w = widths[m];
      if (w > 64)
        corrupt(path, "bad DELTA_BINARY_PACKED bit width");
      size_t bytes = per * size_t(w) / 8;
      size_t avail = std::min(bytes, size_t(e - p));
      size_t cnt = size_t(std::min<uint64_t>(per, left));
      for (size_t j = 0; j < cnt; ++j) {
        v += mind + unpack_one(p, avail, w, j);
        if (out && i < n)
          out[i] = int64_t(v);
        ++i;
      }
      p += avail;
      left -= cnt;
    }
  }
  return p;
}

// Moves the nn dense values at out[0..nn) to the valid positions of
// out[0..n); NULL slots get `zero`.
template <class V> void scatter(V* out, const uint8_t* valid, size_t n, size_t nn, V zero) {
  size_t k = nn;
  for (size_t i = n; i-- > 0;) {
    if (valid[i])
      out[i] = out[--k];
    else
      out[i] = zero;
  }
}

} // namespace

std::string decompress_file(const std::string& path, const std::string& kind) {
  return decompress_into_anon(path, kind);
}

std::string pq::uuid_text(std::string_view raw) {
  static const char* hex = "0123456789abcdef";
  std::string s;
  for (size_t i = 0; i < raw.size(); ++i) {
    if (i == 4 || i == 6 || i == 8 || i == 10)
      s.push_back('-');
    s.push_back(hex[uint8_t(raw[i]) >> 4]);
    s.push_back(hex[uint8_t(raw[i]) & 15]);
  }
  return s;
}

// ------------------------------------------------------------------ reader

struct ParquetReader::Meta {
  std::vector<Leaf> leaves;
  std::vector<Group> groups;
  std::vector<SchemaEl> schema;
};

ParquetReader::ParquetReader(const char* path) : path_(path), meta_(new Meta) {
  int fd = ::open(path, O_RDONLY);
  if (fd < 0)
    fail(std::string("cannot open ") + path);
  struct stat st;
  if (::fstat(fd, &st) == 0 && S_ISREG(st.st_mode) && st.st_size > 0) {
    void* m = ::mmap(nullptr, size_t(st.st_size), PROT_READ, MAP_PRIVATE, fd, 0);
    if (m != MAP_FAILED) {
      data_ = static_cast<const uint8_t*>(m);
      size_ = size_t(st.st_size);
      mapped_ = true;
    }
  }
  if (!mapped_) {
    char buf[1 << 16];
    ssize_t n;
    while ((n = ::read(fd, buf, sizeof buf)) > 0)
      owned_.append(buf, size_t(n));
    data_ = reinterpret_cast<const uint8_t*>(owned_.data());
    size_ = owned_.size();
  }
  ::close(fd);
  if (size_ < 12 || std::memcmp(data_ + size_ - 4, "PAR1", 4) != 0) {
    if (size_ >= 4 && std::memcmp(data_ + size_ - 4, "PARE", 4) == 0)
      fail(path_ + ": encrypted Parquet files are not supported");
    corrupt(path_, "no PAR1 footer");
  }
  uint32_t flen;
  std::memcpy(&flen, data_ + size_ - 8, 4);
  if (flen > size_ - 12)
    corrupt(path_, "bad footer length");
  TIn in{data_ + size_ - 8 - flen, data_ + size_ - 8, &path_};
  std::vector<SchemaEl> schema;
  in.each([&](int16_t id, uint8_t) {
    uint8_t et;
    if (id == 2) {
      size_t n = in.list(et);
      for (size_t i = 0; i < n; ++i)
        schema.push_back(parse_schema_el(in));
      return true;
    }
    if (id == 4) {
      size_t n = in.list(et);
      for (size_t i = 0; i < n; ++i) {
        Group g;
        in.each([&](int16_t gid, uint8_t) {
          if (gid == 1) {
            uint8_t ct;
            size_t nc = in.list(ct);
            for (size_t k = 0; k < nc; ++k)
              g.cols.push_back(parse_chunk(in, path_));
            return true;
          }
          if (gid == 3) {
            g.rows = in.zz();
            return true;
          }
          return false;
        });
        meta_->groups.push_back(std::move(g));
      }
      return true;
    }
    return false;
  });
  if (schema.empty())
    corrupt(path_, "empty schema");
  // Flatten: the leaves in order, each with its top-level column.
  size_t pos = 1;
  auto walk = [&](auto&& self, const std::string& top, bool nested) -> void {
    if (pos >= schema.size())
      corrupt(path_, "truncated schema");
    const SchemaEl& el = schema[pos++];
    std::string t = top.empty() ? el.name : top;
    bool nest = nested || el.children > 0 || el.rep == 2;
    if (el.children > 0) {
      for (int32_t c = 0; c < el.children; ++c)
        self(self, t, true);
    } else {
      meta_->leaves.push_back(Leaf{el, t, nest});
    }
  };
  for (int32_t c = 0; c < schema[0].children; ++c)
    walk(walk, "", false);
  for (const Group& g : meta_->groups)
    if (g.cols.size() != meta_->leaves.size())
      corrupt(path_, "row group column count differs from the schema");
  meta_->schema = std::move(schema);
}

ParquetReader::ParquetReader(ParquetReader& base, size_t part)
    : path_(base.path_), data_(base.data_), size_(base.size_), meta_(base.meta_),
      leaves_(base.leaves_) {
  for (const pq::Column& b : base.cols_)
    cols_.push_back(column_config(b));
  for (const Nest& b : base.nests_) {
    Nest n;
    n.spec = b.spec;
    for (const pq::Column& l : b.leaves)
      n.leaves.push_back(column_config(l));
    n.rl.resize(n.leaves.size());
    n.rv.resize(n.leaves.size());
    nests_.push_back(std::move(n));
  }
  next_g_ = base.gstarts_[part];
  group_end_ = part + 1 < base.gstarts_.size() ? base.gstarts_[part + 1] : meta_->groups.size();
}

size_t ParquetReader::estimate_rows() const {
  size_t n = 0;
  for (size_t g = next_g_, e = std::min(group_end_, meta_->groups.size()); g < e; ++g)
    n += size_t(meta_->groups[g].rows);
  return n;
}

size_t ParquetReader::split(size_t n) {
  size_t g = meta_->groups.size();
  n = std::max<size_t>(1, std::min(n, g));
  gstarts_.clear();
  for (size_t t = 0; t < n; ++t)
    gstarts_.push_back(g * t / n);
  return n;
}

ParquetReader::~ParquetReader() {
  if (mapped_)
    ::munmap(const_cast<uint8_t*>(data_), size_);
}

// ------------------------------------------------------------- Excel

namespace {
struct ZipEntry {
  uint16_t method;
  const uint8_t* data;
  size_t csize, size;
};

std::map<std::string, ZipEntry> zip_entries(const std::string& z, const std::string& path) {
  auto bad = [&]() { fail(path + ": not an xlsx file (bad zip archive)"); };
  auto u16 = [&](size_t p) -> size_t {
    if (p + 2 > z.size())
      bad();
    return size_t(uint8_t(z[p])) | size_t(uint8_t(z[p + 1])) << 8;
  };
  auto u32 = [&](size_t p) -> size_t { return u16(p) | u16(p + 2) << 16; };
  size_t eocd = std::string::npos;
  for (size_t p = z.size() >= 22 ? z.size() - 22 + 1 : 0; p-- > 0;)
    if (z.compare(p, 4, "PK\x05\x06") == 0) {
      eocd = p;
      break;
    }
  if (eocd == std::string::npos)
    bad();
  std::map<std::string, ZipEntry> out;
  size_t n = u16(eocd + 10), p = u32(eocd + 16);
  for (size_t i = 0; i < n; ++i) {
    if (z.compare(p, 4, "PK\x01\x02") != 0)
      bad();
    size_t nlen = u16(p + 28), local = u32(p + 42);
    std::string name = z.substr(p + 46, nlen);
    size_t start = local + 30 + u16(local + 26) + u16(local + 28);
    ZipEntry e{uint16_t(u16(p + 10)), reinterpret_cast<const uint8_t*>(z.data()) + start, u32(p + 20), u32(p + 24)};
    if (start + e.csize > z.size())
      bad();
    out.emplace(std::move(name), e);
    p += 46 + nlen + u16(p + 30) + u16(p + 32);
  }
  return out;
}

bool zip_read(const std::map<std::string, ZipEntry>& es, const std::string& name, std::string& out,
              const std::string& path) {
  auto it = es.find(name);
  if (it == es.end())
    return false;
  const ZipEntry& e = it->second;
  if (e.method == 0) {
    out.assign(reinterpret_cast<const char*>(e.data), e.csize);
  } else if (e.method == 8) {
    out.assign(e.size, '\0');
    if (e.size && !gzip(e.data, e.csize, reinterpret_cast<uint8_t*>(out.data()), e.size, path, -15))
      fail(path + ": " + name + ": corrupt compressed data");
  } else {
    fail(path + ": " + name + ": unsupported zip compression method " + std::to_string(e.method));
  }
  return true;
}

std::string xml_unescape(std::string_view s) {
  std::string out;
  out.reserve(s.size());
  for (size_t i = 0; i < s.size(); ++i) {
    if (s[i] != '&') {
      out += s[i];
      continue;
    }
    size_t semi = s.find(';', i);
    if (semi == std::string_view::npos) {
      out += s.substr(i);
      break;
    }
    std::string_view e = s.substr(i + 1, semi - i - 1);
    uint32_t cp = 0;
    if (e == "amp")
      cp = '&';
    else if (e == "lt")
      cp = '<';
    else if (e == "gt")
      cp = '>';
    else if (e == "quot")
      cp = '"';
    else if (e == "apos")
      cp = '\'';
    else if (e.size() > 1 && e[0] == '#')
      cp = uint32_t(std::strtoul(std::string(e.substr(e[1] == 'x' ? 2 : 1)).c_str(), nullptr, e[1] == 'x' ? 16 : 10));
    if (!cp) {
      out += s.substr(i, semi - i + 1);
    } else if (cp < 0x80) {
      out += char(cp);
    } else if (cp < 0x800) {
      out += char(0xC0 | (cp >> 6));
      out += char(0x80 | (cp & 0x3F));
    } else if (cp < 0x10000) {
      out += char(0xE0 | (cp >> 12));
      out += char(0x80 | ((cp >> 6) & 0x3F));
      out += char(0x80 | (cp & 0x3F));
    } else {
      out += char(0xF0 | (cp >> 18));
      out += char(0x80 | ((cp >> 12) & 0x3F));
      out += char(0x80 | ((cp >> 6) & 0x3F));
      out += char(0x80 | (cp & 0x3F));
    }
    i = semi;
  }
  return out;
}

// A minimal XML scanner: calls f(kind, name, attrs_or_text, self_closing)
// with kind 'o' (open), 'c' (close) or 't' (text); names lose their prefix.
template <class F> void xml_scan(std::string_view s, F&& f) {
  auto local = [](std::string_view n) {
    size_t c = n.rfind(':');
    return c == std::string_view::npos ? n : n.substr(c + 1);
  };
  size_t i = 0;
  while (i < s.size()) {
    if (s[i] == '<') {
      size_t end = s.find('>', i);
      if (end == std::string_view::npos)
        return;
      std::string_view tag = s.substr(i + 1, end - i - 1);
      if (tag.substr(0, 8) == "![CDATA[") {
        size_t close = s.find("]]>", i);
        if (close == std::string_view::npos)
          return;
        f('t', std::string_view{}, s.substr(i + 9, close - i - 9), false);
        i = close + 3;
        continue;
      }
      if (!tag.empty() && tag[0] == '/') {
        f('c', local(tag.substr(1)), std::string_view{}, false);
      } else if (!tag.empty() && tag[0] != '?' && tag[0] != '!') {
        bool selfc = tag.back() == '/';
        if (selfc)
          tag.remove_suffix(1);
        size_t sp = tag.find_first_of(" \t\r\n");
        std::string_view name = sp == std::string_view::npos ? tag : tag.substr(0, sp);
        std::string_view attrs = sp == std::string_view::npos ? std::string_view{} : tag.substr(sp);
        f('o', local(name), attrs, selfc);
      }
      i = end + 1;
    } else {
      size_t end = s.find('<', i);
      if (end == std::string_view::npos)
        end = s.size();
      f('t', std::string_view{}, s.substr(i, end - i), false);
      i = end;
    }
  }
}

std::string xml_attr(std::string_view attrs, std::string_view name) {
  size_t i = 0;
  while (true) {
    size_t eq = attrs.find('=', i);
    if (eq == std::string_view::npos)
      return "";
    std::string_view key = attrs.substr(i, eq - i);
    while (!key.empty() && std::isspace(static_cast<unsigned char>(key.front())))
      key.remove_prefix(1);
    while (!key.empty() && std::isspace(static_cast<unsigned char>(key.back())))
      key.remove_suffix(1);
    size_t c = key.rfind(':');
    if (c != std::string_view::npos)
      key = key.substr(c + 1);
    size_t q = attrs.find_first_of("\"'", eq);
    if (q == std::string_view::npos)
      return "";
    size_t close = attrs.find(attrs[q], q + 1);
    if (close == std::string_view::npos)
      return "";
    if (key == name)
      return xml_unescape(attrs.substr(q + 1, close - q - 1));
    i = close + 1;
  }
}

// "B12" -> column 1 (row ignored); -1 if not a reference.
int64_t xlsx_col(std::string_view r) {
  int64_t c = 0;
  size_t i = 0;
  for (; i < r.size() && std::isalpha(static_cast<unsigned char>(r[i])); ++i)
    c = c * 26 + (std::toupper(static_cast<unsigned char>(r[i])) - 'A' + 1);
  return i ? c - 1 : -1;
}

std::string xlsx_col_name(uint32_t c) {
  std::string s;
  for (;;) {
    s.insert(s.begin(), char('A' + c % 26));
    if (c < 26)
      break;
    c = c / 26 - 1;
  }
  return s;
}
} // namespace

std::string xlsx_csv(const char* path, const char* sheet, uint32_t c0, uint32_t c1, uint32_t r0,
                     uint32_t r1, bool stop_at_empty, const char* types) {
  std::string file;
  {
    int fd = ::open(path, O_RDONLY);
    if (fd < 0)
      fail(std::string("cannot open ") + path);
    char buf[1 << 16];
    ssize_t n;
    while ((n = ::read(fd, buf, sizeof buf)) > 0)
      file.append(buf, size_t(n));
    ::close(fd);
  }
  const std::string where = path;
  auto es = zip_entries(file, where);
  std::string wb, rels, ss, xml;
  if (!zip_read(es, "xl/workbook.xml", wb, where))
    fail(where + ": not an xlsx file (no xl/workbook.xml)");
  zip_read(es, "xl/_rels/workbook.xml.rels", rels, where);
  std::map<std::string, std::string> targets;
  xml_scan(rels, [&](char k, std::string_view n, std::string_view a, bool) {
    if (k == 'o' && n == "Relationship") {
      std::string t = xml_attr(a, "Target");
      targets[xml_attr(a, "Id")] = !t.empty() && t[0] == '/' ? t.substr(1) : "xl/" + t;
    }
  });
  std::string spath;
  size_t nsheets = 0;
  xml_scan(wb, [&](char k, std::string_view n, std::string_view a, bool) {
    if (k == 'o' && n == "sheet") {
      ++nsheets;
      if (spath.empty() && xml_attr(a, "name") == sheet) {
        auto it = targets.find(xml_attr(a, "id"));
        spath = it != targets.end() ? it->second : "xl/worksheets/sheet" + std::to_string(nsheets) + ".xml";
      }
    }
  });
  if (spath.empty() || !zip_read(es, spath, xml, where))
    fail(where + ": sheet \"" + sheet + "\" not found");
  std::vector<std::string> strings;
  if (zip_read(es, "xl/sharedStrings.xml", ss, where)) {
    std::string cur;
    bool in_t = false;
    int skip = 0;
    xml_scan(ss, [&](char k, std::string_view n, std::string_view a, bool selfc) {
      if (k == 'o' && n == "si") {
        cur.clear();
        if (selfc)
          strings.emplace_back();
      } else if (k == 'c' && n == "si") {
        strings.push_back(std::move(cur));
        cur.clear();
      } else if (k == 'o' && n == "rPh" && !selfc) {
        ++skip;
      } else if (k == 'c' && n == "rPh") {
        --skip;
      } else if (k == 'o' && n == "t" && !selfc) {
        in_t = true;
      } else if (k == 'c' && n == "t") {
        in_t = false;
      } else if (k == 't' && in_t && skip == 0) {
        cur += xml_unescape(a);
      }
    });
  }

  const size_t width = c1 - c0 + 1;
  std::string out;
  for (size_t i = 0; i < width; ++i)
    out += (i ? ",c" : "c") + std::to_string(i);
  out += '\n';
  // The current row's cells: kind ('n', 's', 'b' or 0) and text.
  std::vector<std::pair<char, std::string>> cells(width);
  uint32_t row = 0, next_row = r0;
  int64_t col = -1;
  std::string kind, val;
  bool in_v = false, in_t = false, has = false, done = false, any = false;
  auto quote = [](std::string& o, std::string_view s) {
    o += '"';
    for (char ch : s) {
      if (ch == '"')
        o += '"';
      o += ch;
    }
    o += '"';
  };
  auto serial = [&](const std::string& text, size_t i, bool ts) {
    char* end;
    double v = std::strtod(text.c_str(), &end);
    if (end == text.c_str())
      fail(where + ": read_xlsx: Failed to parse cell '" + xlsx_col_name(uint32_t(c0 + i)) + std::to_string(row) + "'");
    // Excel's day 0 is 1899-12-30.
    int64_t us = int64_t(std::llround(v * 86400e6)) - int64_t(25569) * 86400000000LL;
    Timestamp t(us);
    if (ts)
      return to_text(t);
    return to_text(Date{int32_t(ts_days(t))});
  };
  auto emit_row = [&]() {
    for (size_t i = 0; i < width; ++i) {
      if (i)
        out += ',';
      auto& [k, text] = cells[i];
      if (!k)
        continue;
      char t = types[i];
      if (k == 's') {
        if (t == 'N')
          fail("Invalid Input Error: read_xlsx: Failed to parse cell '" + xlsx_col_name(uint32_t(c0 + i)) + std::to_string(row) + "': Could not convert string '" + text + "' to DOUBLE");
        quote(out, text);
      } else if (k == 'b') {
        out += t == 'B' ? (text == "1" ? "true" : "false") : text;
      } else if (t == 'D' || t == 'T') {
        out += serial(text, i, t == 'T');
      } else {
        out += text;
      }
    }
    out += '\n';
  };
  // Rows missing between r0 and the current row: empty rows.
  auto finish_row = [&]() {
    if (row < r0 || done)
      return;
    if (r1 && row > r1) {
      done = true;
      return;
    }
    if (row > next_row) {
      if (stop_at_empty) {
        done = true;
        return;
      }
      for (; next_row < row; ++next_row)
        out.append(width - 1, ',') += '\n';
    }
    if (!any && stop_at_empty) {
      done = true;
      return;
    }
    emit_row();
    next_row = row + 1;
  };
  xml_scan(xml, [&](char k, std::string_view n, std::string_view a, bool selfc) {
    if (done)
      return;
    if (k == 'o' && n == "row") {
      std::string r = xml_attr(a, "r");
      row = r.empty() ? row + 1 : uint32_t(std::strtoul(r.c_str(), nullptr, 10));
      col = -1;
      for (auto& c : cells)
        c.first = 0;
      any = false;
      if (selfc)
        finish_row();
    } else if (k == 'c' && n == "row") {
      finish_row();
    } else if (k == 'o' && n == "c") {
      std::string r = xml_attr(a, "r");
      col = r.empty() ? col + 1 : xlsx_col(r);
      kind = xml_attr(a, "t");
      val.clear();
      has = false;
    } else if (k == 'o' && n == "v" && !selfc) {
      in_v = true;
    } else if (k == 'c' && n == "v") {
      in_v = false;
    } else if (k == 'o' && n == "t" && !selfc) {
      in_t = true;
    } else if (k == 'c' && n == "t") {
      in_t = false;
    } else if (k == 't' && (in_v || (in_t && kind == "inlineStr"))) {
      val += xml_unescape(a);
      has = true;
    } else if (k == 'c' && n == "c") {
      if (!has || kind == "e" || col < int64_t(c0) || col > int64_t(c1))
        return;
      auto& cell = cells[size_t(col - c0)];
      if (kind == "s") {
        size_t i = std::strtoul(val.c_str(), nullptr, 10);
        if (i >= strings.size())
          return;
        cell = {'s', strings[i]};
      } else if (kind == "str" || kind == "inlineStr") {
        cell = {'s', val};
      } else if (kind == "b") {
        cell = {'b', val};
      } else {
        while (!val.empty() && std::isspace(static_cast<unsigned char>(val.back())))
          val.pop_back();
        cell = {'n', val};
      }
      any = true;
    }
  });
  // A range past the sheet's last row ends there.
  int fd = anon_file("castql-xlsx");
  if (fd < 0 || ::write(fd, out.data(), out.size()) != ssize_t(out.size()))
    fail("cannot write a temporary file for " + where);
  return fd_path(fd);
}

// ------------------------------------------------------------- JSON

JsonReader::JsonReader(const char* path, int format, bool records)
    : path_(path), format_(format), records_(records) {
  int fd = ::open(path, O_RDONLY);
  if (fd < 0)
    fail(std::string("cannot open ") + path);
  char buf[1 << 16];
  ssize_t n;
  while ((n = ::read(fd, buf, sizeof buf)) > 0)
    data_.append(buf, size_t(n));
  ::close(fd);
  p_ = data_.data();
  end_ = p_ + data_.size();
  // A UTF-8 byte order mark.
  if (data_.size() >= 3 && std::memcmp(p_, "\xEF\xBB\xBF", 3) == 0)
    p_ += 3;
  const char* s = ws(p_, end_);
  if (format_ == 2) {
    array_ = true;
  } else if (format_ == 0 && s < end_ && *s == '[') {
    const char* q = skip(s, end_);
    array_ = q && ws(q, end_) == end_;
  }
  if (array_) {
    if (s >= end_ || *s != '[')
      fail(path_ + ": expected a JSON array (format='array')");
    p_ = s + 1;
  }
}

size_t JsonReader::column(std::string_view name, const char* json_nodes, const char* fmts) {
  for (size_t i = 0; i < cols_.size(); ++i)
    if (cols_[i].name == name)
      return i;
  std::vector<std::string> fl;
  for (std::string_view f = fmts; !f.empty();) {
    size_t k = f.find('\x1f');
    fl.emplace_back(f.substr(0, k));
    f = k == f.npos ? std::string_view() : f.substr(k + 1);
  }
  cols_.push_back(Col{std::string(name), json_nodes, std::move(fl)});
  spans_.emplace_back();
  return cols_.size() - 1;
}

void JsonReader::bad(const char* col, const char* what) const {
  size_t line = 1 + size_t(std::count(static_cast<const char*>(data_.data()), std::min(p_, end_), '\n'));
  fail(path_ + ": " + what + " (column \"" + col + "\", near line " + std::to_string(line) + ")");
}

bool JsonReader::step() {
  const char* p = ws(p_, end_);
  if (array_) {
    if (started_) {
      if (p < end_ && *p == ',')
        p = ws(p + 1, end_);
      else if (p < end_ && *p == ']')
        return false;
      else
        fail(path_ + ": expected , or ] after a value of the JSON array");
    } else if (p < end_ && *p == ']') {
      return false;
    }
  }
  if (p >= end_) {
    if (array_)
      fail(path_ + ": unterminated JSON array");
    return false;
  }
  started_ = true;
  const char* e = skip(p, end_);
  if (!e) {
    p_ = p;
    fail(path_ + ": invalid JSON near line " +
         std::to_string(1 + std::count(static_cast<const char*>(data_.data()), p, '\n')));
  }
  p_ = e;
  for (Span& s : spans_)
    s = Span{};
  if (!records_) {
    if (!spans_.empty() && !(e - p == 4 && std::memcmp(p, "null", 4) == 0))
      spans_[0] = Span{p, e};
    return true;
  }
  if (*p != '{')
    fail(path_ + ": expected a JSON object (records=true) near line " +
         std::to_string(1 + std::count(static_cast<const char*>(data_.data()), p, '\n')));
  // The keys: each requested one's value span (the last one wins).
  const char* q = ws(p + 1, e);
  if (q < e && *q == '}')
    return true;
  for (;;) {
    q = ws(q, e);
    const char* ks = q + 1;
    std::string unescaped;
    std::string_view key;
    const char* kq = ks;
    while (kq < e && *kq != '"' && *kq != '\\')
      ++kq;
    if (kq < e && *kq == '"') {
      key = std::string_view(ks, size_t(kq - ks));
      q = kq + 1;
    } else {
      unescaped = str(q, e);
      key = unescaped;
    }
    q = ws(q, e);
    if (q >= e || *q != ':')
      fail(path_ + ": expected : in a JSON object");
    q = ws(q + 1, e);
    const char* ve = skip(q, e);
    for (size_t i = 0; i < cols_.size(); ++i)
      if (cols_[i].name == key)
        spans_[i] = (ve - q == 4 && std::memcmp(q, "null", 4) == 0) ? Span{} : Span{q, ve};
    q = ws(ve, e);
    if (q < e && *q == ',')
      ++q;
    else
      break;
  }
  return true;
}

namespace json {

std::string fmt_double(double v) {
  if (std::isnan(v))
    return "NaN";
  if (std::isinf(v))
    return v < 0 ? "-Infinity" : "Infinity";
  // Shortest round-trip digits, laid out as yyjson does: fixed notation
  // for exponents -6..20 (with ".0" if whole), else 1.5e-7 / 1e21.
  char buf[64];
  auto r = std::to_chars(buf, buf + sizeof buf, v, std::chars_format::scientific);
  std::string_view t(buf, size_t(r.ptr - buf));
  std::string out;
  if (t[0] == '-') {
    out += '-';
    t.remove_prefix(1);
  }
  size_t epos = t.find('e');
  std::string digits;
  for (char c : t.substr(0, epos))
    if (c != '.')
      digits += c;
  int exp = std::atoi(std::string(t.substr(epos + 1)).c_str());
  if (exp >= -6 && exp <= 20) {
    if (exp >= 0) {
      std::string ip = digits.substr(0, std::min(digits.size(), size_t(exp) + 1));
      while (ip.size() < size_t(exp) + 1)
        ip += '0';
      std::string fp = digits.size() > size_t(exp) + 1 ? digits.substr(size_t(exp) + 1) : "0";
      out += ip + "." + fp;
    } else {
      out += "0." + std::string(size_t(-exp - 1), '0') + digits;
    }
  } else {
    out += digits.substr(0, 1);
    if (digits.size() > 1)
      out += "." + digits.substr(1);
    out += "e" + std::to_string(exp);
  }
  return out;
}

const char* skip(const char* p, const char* e) {
  p = ws(p, e);
  if (p >= e)
    return nullptr;
  if (*p == '"') {
    for (++p; p < e; ++p) {
      if (*p == '\\')
        ++p;
      else if (*p == '"')
        return p + 1;
    }
    return nullptr;
  }
  if (*p == '[' || *p == '{') {
    int depth = 0;
    for (; p < e; ++p) {
      char c = *p;
      if (c == '"') {
        for (++p; p < e && *p != '"'; ++p)
          if (*p == '\\')
            ++p;
        if (p >= e)
          return nullptr;
      } else if (c == '[' || c == '{') {
        ++depth;
      } else if (c == ']' || c == '}') {
        if (--depth == 0)
          return p + 1;
      }
    }
    return nullptr;
  }
  const char* s = p;
  token(p, e);
  return p > s ? p : nullptr;
}

std::string str(const char*& p, const char* e) {
  std::string out;
  ++p; // "
  while (p < e && *p != '"') {
    if (*p != '\\') {
      out += *p++;
      continue;
    }
    if (++p >= e)
      break;
    char c = *p++;
    switch (c) {
    case 'b': out += '\b'; break;
    case 'f': out += '\f'; break;
    case 'n': out += '\n'; break;
    case 'r': out += '\r'; break;
    case 't': out += '\t'; break;
    case 'u': {
      auto hex = [&]() -> uint32_t {
        uint32_t v = 0;
        for (int i = 0; i < 4 && p < e; ++i, ++p) {
          char h = *p;
          v = v * 16 + uint32_t(h >= 'a' ? h - 'a' + 10 : h >= 'A' ? h - 'A' + 10 : h - '0');
        }
        return v;
      };
      uint32_t cp = hex();
      if (cp >= 0xd800 && cp < 0xdc00 && e - p >= 6 && p[0] == '\\' && p[1] == 'u') {
        p += 2;
        uint32_t lo = hex();
        cp = 0x10000 + ((cp - 0xd800) << 10) + ((lo - 0xdc00) & 0x3ff);
      }
      if (cp < 0x80) {
        out += char(cp);
      } else if (cp < 0x800) {
        out += char(0xc0 | (cp >> 6));
        out += char(0x80 | (cp & 0x3f));
      } else if (cp < 0x10000) {
        out += char(0xe0 | (cp >> 12));
        out += char(0x80 | ((cp >> 6) & 0x3f));
        out += char(0x80 | (cp & 0x3f));
      } else {
        out += char(0xf0 | (cp >> 18));
        out += char(0x80 | ((cp >> 12) & 0x3f));
        out += char(0x80 | ((cp >> 6) & 0x3f));
        out += char(0x80 | (cp & 0x3f));
      }
      break;
    }
    default: out += c;
    }
  }
  if (p < e)
    ++p;
  return out;
}

void put_string(std::string& out, std::string_view s) {
  static const char* hex = "0123456789ABCDEF";
  out += '"';
  for (char c : s) {
    switch (c) {
    case '"': out += "\\\""; break;
    case '\\': out += "\\\\"; break;
    case '\b': out += "\\b"; break;
    case '\f': out += "\\f"; break;
    case '\n': out += "\\n"; break;
    case '\r': out += "\\r"; break;
    case '\t': out += "\\t"; break;
    default:
      if (uint8_t(c) < 0x20) {
        out += "\\u00";
        out += hex[uint8_t(c) >> 4];
        out += hex[uint8_t(c) & 15];
      } else {
        out += c;
      }
    }
  }
  out += '"';
}

namespace {
bool is_num_start(char c) { return c == '-' || (c >= '0' && c <= '9'); }

// A number token as written again: integers in range and
// overflowing values as written, other numbers as doubles.
void put_number(std::string& out, std::string_view t) {
  bool frac = t.find_first_of(".eE") != std::string_view::npos;
  if (!frac) {
    out += t;
    return;
  }
  double d = std::strtod(std::string(t).c_str(), nullptr);
  if (std::isinf(d))
    out += t;
  else
    out += fmt_double(d);
}

void minify_into(std::string& out, const char*& p, const char* e) {
  p = ws(p, e);
  if (p >= e)
    return;
  char c = *p;
  if (c == '"') {
    put_string(out, str(p, e));
  } else if (c == '[' || c == '{') {
    const char close = c == '[' ? ']' : '}';
    out += c;
    p = ws(p + 1, e);
    bool first = true;
    while (p < e && *p != close) {
      if (!first)
        out += ',';
      first = false;
      if (c == '{') {
        put_string(out, str(p, e));
        p = ws(p, e);
        if (p < e && *p == ':')
          ++p;
        out += ':';
      }
      minify_into(out, p, e);
      p = ws(p, e);
      if (p < e && *p == ',')
        p = ws(p + 1, e);
    }
    if (p < e)
      ++p;
    out += close;
  } else if (is_num_start(c)) {
    std::string_view t = token(p, e);
    // -inf / -nan are literals.
    if (t.size() > 1 && !(t[1] >= '0' && t[1] <= '9') && t[0] == '-')
      out += t[1] == 'n' || t[1] == 'N' ? "NaN" : "-Infinity";
    else
      put_number(out, t);
  } else {
    std::string_view t = token(p, e);
    if (t.size() && (t[0] == 'n' || t[0] == 'N') && t.size() == 3 && (t[1] == 'a' || t[1] == 'A'))
      out += "NaN";
    else if (t.size() && (t[0] == 'i' || t[0] == 'I'))
      out += "Infinity";
    else
      out += t;
  }
}

// A validating parser (yyjson's leniencies: trailing commas, NaN and
// Infinity literals). Returns false at the first error, with p there.
struct Validator {
  const char* p;
  const char* e;
  int depth = 0;
  bool lit(std::string_view w) {
    if (size_t(e - p) < w.size())
      return false;
    for (size_t i = 0; i < w.size(); ++i)
      if ((p[i] | 32) != (w[i] | 32))
        return false;
    p += w.size();
    return true;
  }
  bool string() {
    ++p;
    while (p < e && *p != '"') {
      if (uint8_t(*p) < 0x20)
        return false;
      if (*p == '\\') {
        if (++p >= e)
          return false;
        if (*p == 'u') {
          for (int i = 0; i < 4; ++i)
            if (++p >= e || !std::isxdigit(uint8_t(*p)))
              return false;
        }
      }
      ++p;
    }
    if (p >= e)
      return false;
    ++p;
    return true;
  }
  bool number() {
    if (*p == '-')
      ++p;
    if (p < e && (*p == 'i' || *p == 'I'))
      return lit("infinity") || lit("inf");
    if (p < e && (*p == 'n' || *p == 'N'))
      return lit("nan");
    if (p >= e || !(*p >= '0' && *p <= '9'))
      return false;
    if (*p == '0') {
      ++p;
      if (p < e && *p >= '0' && *p <= '9')
        return false;
    } else {
      while (p < e && *p >= '0' && *p <= '9')
        ++p;
    }
    if (p < e && *p == '.') {
      ++p;
      if (p >= e || !(*p >= '0' && *p <= '9'))
        return false;
      while (p < e && *p >= '0' && *p <= '9')
        ++p;
    }
    if (p < e && (*p == 'e' || *p == 'E')) {
      ++p;
      if (p < e && (*p == '+' || *p == '-'))
        ++p;
      if (p >= e || !(*p >= '0' && *p <= '9'))
        return false;
      while (p < e && *p >= '0' && *p <= '9')
        ++p;
    }
    return true;
  }
  bool value() {
    p = ws(p, e);
    if (p >= e)
      return false;
    switch (*p) {
    case '"': return string();
    case '[':
    case '{': {
      if (++depth > 1000)
        return false;
      const bool obj = *p == '{';
      const char close = obj ? '}' : ']';
      p = ws(p + 1, e);
      while (p < e && *p != close) {
        if (obj) {
          if (*p != '"' || !string())
            return false;
          p = ws(p, e);
          if (p >= e || *p != ':')
            return false;
          ++p;
        }
        if (!value())
          return false;
        p = ws(p, e);
        if (p < e && *p == ',')
          p = ws(p + 1, e);
        else if (p >= e || *p != close)
          return false;
      }
      if (p >= e)
        return false;
      ++p;
      --depth;
      return true;
    }
    case 't': return lit("true");
    case 'f': return lit("false");
    case 'n':
    case 'N': return lit("null") || lit("nan");
    case 'i':
    case 'I': return lit("infinity") || lit("inf");
    default: return number();
    }
  }
};
} // namespace

std::string raw(const char*& p, const char* e) {
  std::string out;
  minify_into(out, p, e);
  return out;
}

size_t invalid_at(std::string_view s) {
  Validator v{s.data(), s.data() + s.size()};
  if (!v.value())
    return size_t(v.p - s.data());
  const char* q = ws(v.p, v.e);
  return q == v.e ? std::string_view::npos : size_t(q - s.data());
}

std::string_view check(std::string_view s) {
  size_t at = invalid_at(s);
  if (at != std::string_view::npos)
    fail("Conversion Error: Malformed JSON at byte " + std::to_string(at) + " of input: unexpected character.  Input: \"" +
         std::string(s) + "\"");
  const char* b = ws(s.data(), s.data() + s.size());
  const char* e = s.data() + s.size();
  while (e > b && (e[-1] == ' ' || e[-1] == '\n' || e[-1] == '\t' || e[-1] == '\r'))
    --e;
  return {b, size_t(e - b)};
}

std::string minify(std::string_view v) {
  const char* p = v.data();
  return raw(p, p + v.size());
}

namespace {
void pretty_into(std::string& out, const char*& p, const char* e, int indent) {
  p = ws(p, e);
  if (p >= e)
    return;
  char c = *p;
  if (c != '[' && c != '{') {
    minify_into(out, p, e);
    return;
  }
  const char close = c == '[' ? ']' : '}';
  p = ws(p + 1, e);
  if (p < e && *p == close) {
    ++p;
    out += c;
    out += close;
    return;
  }
  out += c;
  bool first = true;
  while (p < e && *p != close) {
    out += first ? "\n" : ",\n";
    first = false;
    out += std::string(size_t(indent + 4), ' ');
    if (c == '{') {
      put_string(out, str(p, e));
      p = ws(p, e);
      if (p < e && *p == ':')
        ++p;
      out += ": ";
    }
    pretty_into(out, p, e, indent + 4);
    p = ws(p, e);
    if (p < e && *p == ',')
      p = ws(p + 1, e);
  }
  if (p < e)
    ++p;
  out += '\n';
  out += std::string(size_t(indent), ' ');
  out += close;
}

// The members (key, value view) of an object, or the elements of an array.
template <class F> void each(std::string_view v, F&& f) {
  const char* p = v.data();
  const char* e = p + v.size();
  p = ws(p, e);
  if (p >= e || (*p != '[' && *p != '{'))
    return;
  const bool obj = *p == '{';
  const char close = obj ? '}' : ']';
  p = ws(p + 1, e);
  while (p < e && *p != close) {
    std::string key;
    if (obj) {
      key = str(p, e);
      p = ws(p, e);
      if (p < e && *p == ':')
        ++p;
      p = ws(p, e);
    }
    const char* end = skip(p, e);
    if (!end)
      return;
    if (!f(std::move(key), std::string_view(p, size_t(end - p))))
      return;
    p = ws(end, e);
    if (p < e && *p == ',')
      p = ws(p + 1, e);
  }
}
char kind(std::string_view v) { return v.empty() ? 0 : v[0]; }
} // namespace

std::string pretty(std::string_view v) {
  std::string out;
  const char* p = v.data();
  pretty_into(out, p, p + v.size(), 0);
  return out;
}

const char* type_of(std::string_view v) {
  switch (kind(v)) {
  case '{': return "OBJECT";
  case '[': return "ARRAY";
  case '"': return "VARCHAR";
  case 't':
  case 'f': return "BOOLEAN";
  case 'n': return "NULL";
  default: break;
  }
  if (v.find_first_of(".eEnNiI") != std::string_view::npos)
    return "DOUBLE";
  if (v[0] == '-') {
    int64_t x;
    auto r = std::from_chars(v.data(), v.data() + v.size(), x);
    return r.ec == std::errc() ? "BIGINT" : "DOUBLE";
  }
  uint64_t x;
  auto r = std::from_chars(v.data(), v.data() + v.size(), x);
  return r.ec == std::errc() ? "UBIGINT" : "DOUBLE";
}

Path parse_path(std::string_view s) {
  Path path;
  auto bad = [&](size_t at) {
    fail("Binder Error: JSON path error near '" + std::string(s.substr(std::min(at, s.size()))) + "'");
  };
  if (s.empty() || (s[0] != '$' && s[0] != '/')) {
    path.segs.push_back({Seg::Key, std::string(s)});
    return path;
  }
  if (s[0] == '/') {
    size_t i = 1;
    while (i <= s.size()) {
      size_t j = s.find('/', i);
      if (j == std::string_view::npos)
        j = s.size();
      std::string tok;
      for (size_t k = i; k < j; ++k) {
        if (s[k] == '~' && k + 1 < j && (s[k + 1] == '0' || s[k + 1] == '1')) {
          tok += s[k + 1] == '0' ? '~' : '/';
          ++k;
        } else {
          tok += s[k];
        }
      }
      path.segs.push_back({Seg::Pointer, tok});
      i = j + 1;
      if (j == s.size())
        break;
    }
    return path;
  }
  size_t i = 1;
  while (i < s.size()) {
    if (s[i] == '.') {
      ++i;
      bool descend = false;
      if (i < s.size() && s[i] == '.') {
        descend = true;
        ++i;
      }
      if (i >= s.size())
        bad(i - 1);
      std::string key;
      if (s[i] == '*') {
        ++i;
        if (descend)
          bad(i);
        path.segs.push_back({Seg::AnyKey});
        path.multi = true;
        continue;
      }
      if (s[i] == '"') {
        size_t j = ++i;
        while (j < s.size() && s[j] != '"') {
          if (s[j] == '\\' && j + 1 < s.size())
            ++j;
          key += s[j++];
        }
        if (j >= s.size())
          bad(i - 1);
        i = j + 1;
      } else {
        size_t j = i;
        while (j < s.size() && s[j] != '.' && s[j] != '[')
          key += s[j++];
        if (key.empty())
          bad(i - 1);
        i = j;
      }
      path.segs.push_back({descend ? Seg::Descend : Seg::Key, key});
      if (descend)
        path.multi = true;
    } else if (s[i] == '[') {
      size_t j = s.find(']', i);
      if (j == std::string_view::npos)
        bad(i);
      std::string_view in = s.substr(i + 1, j - i - 1);
      if (in == "*") {
        path.segs.push_back({Seg::AnyIndex});
        path.multi = true;
      } else if (!in.empty() && in[0] == '#') {
        int64_t n = 0;
        if (in.size() > 1) {
          if (in[1] != '-')
            bad(i);
          auto r = std::from_chars(in.data() + 2, in.data() + in.size(), n);
          if (r.ec != std::errc() || r.ptr != in.data() + in.size())
            bad(i);
        }
        path.segs.push_back({Seg::FromEnd, {}, n});
      } else {
        int64_t n = 0;
        auto r = std::from_chars(in.data(), in.data() + in.size(), n);
        if (in.empty() || r.ec != std::errc() || r.ptr != in.data() + in.size() || n < 0)
          bad(i);
        path.segs.push_back({Seg::Index, {}, n});
      }
      i = j + 1;
    } else {
      bad(i);
    }
  }
  return path;
}

const Path& cached_path(std::string_view p) {
  static thread_local std::string last;
  static thread_local Path path;
  static thread_local bool set = false;
  if (!set || p != last) {
    path = parse_path(p);
    last = std::string(p);
    set = true;
  }
  return path;
}

void select(std::string_view v, const std::vector<Seg>& segs, size_t from, std::vector<std::string_view>& out) {
  if (from == segs.size()) {
    out.push_back(v);
    return;
  }
  const Seg& s = segs[from];
  const char k = kind(v);
  switch (s.k) {
  case Seg::Key:
    if (k == '{')
      each(v, [&](std::string key, std::string_view x) {
        if (key != s.key)
          return true;
        select(x, segs, from + 1, out);
        return false;
      });
    break;
  case Seg::Pointer:
    if (k == '{') {
      each(v, [&](std::string key, std::string_view x) {
        if (key != s.key)
          return true;
        select(x, segs, from + 1, out);
        return false;
      });
    } else if (k == '[') {
      int64_t n = -1;
      auto r = std::from_chars(s.key.data(), s.key.data() + s.key.size(), n);
      if (s.key.empty() || r.ec != std::errc() || r.ptr != s.key.data() + s.key.size() || n < 0)
        break;
      int64_t i = 0;
      each(v, [&](std::string, std::string_view x) {
        if (i++ != n)
          return true;
        select(x, segs, from + 1, out);
        return false;
      });
    }
    break;
  case Seg::Index:
  case Seg::FromEnd:
    if (k == '[') {
      int64_t n = s.i;
      if (s.k == Seg::FromEnd) {
        int64_t len = 0;
        each(v, [&](std::string, std::string_view) { return ++len, true; });
        n = len - s.i;
        if (n < 0)
          break;
      }
      int64_t i = 0;
      each(v, [&](std::string, std::string_view x) {
        if (i++ != n)
          return true;
        select(x, segs, from + 1, out);
        return false;
      });
    }
    break;
  case Seg::AnyKey:
    if (k == '{')
      each(v, [&](std::string, std::string_view x) { return select(x, segs, from + 1, out), true; });
    break;
  case Seg::AnyIndex:
    if (k == '[')
      each(v, [&](std::string, std::string_view x) { return select(x, segs, from + 1, out), true; });
    break;
  case Seg::Descend:
    if (k == '{' || k == '[')
      each(v, [&](std::string key, std::string_view x) {
        if (k == '{' && key == s.key)
          select(x, segs, from + 1, out);
        select(x, segs, from, out);
        return true;
      });
    break;
  }
}

std::optional<std::string_view> find(std::string_view doc, const Path& p) {
  std::vector<std::string_view> out;
  select(doc, p.segs, 0, out);
  if (out.empty())
    return std::nullopt;
  return out[0];
}

std::optional<std::string_view> find_index(std::string_view doc, int64_t i) {
  Path p;
  p.segs.push_back(i < 0 ? Seg{Seg::FromEnd, {}, -i} : Seg{Seg::Index, {}, i});
  return find(doc, p);
}

std::optional<std::string> as_text(std::string_view v) {
  if (kind(v) == 'n' && v == "null")
    return std::nullopt;
  const char* p = v.data();
  if (kind(v) == '"')
    return str(p, p + v.size());
  return raw(p, p + v.size());
}

namespace {
bool matches(std::string_view h, std::string_view n);
bool contains_any(std::string_view h, std::string_view n) {
  if (matches(h, n))
    return true;
  bool found = false;
  each(h, [&](std::string, std::string_view x) { return !(found = contains_any(x, n)); });
  return found;
}
bool matches(std::string_view h, std::string_view n) {
  const char hk = kind(h), nk = kind(n);
  if (nk == '{') {
    if (hk != '{')
      return false;
    bool all = true;
    each(n, [&](std::string key, std::string_view nv) {
      bool hit = false;
      each(h, [&](std::string hkey, std::string_view hv) {
        if (hkey == key && contains_any(hv, nv))
          hit = true;
        return !hit;
      });
      return all = hit;
    });
    return all;
  }
  if (nk == '[') {
    if (hk != '[')
      return false;
    bool all = true;
    each(n, [&](std::string, std::string_view nv) {
      bool hit = false;
      each(h, [&](std::string, std::string_view hv) { return !(hit = matches(hv, nv)); });
      return all = hit;
    });
    return all;
  }
  return hk != '{' && hk != '[' && minify(h) == minify(n);
}
} // namespace

bool contains(std::string_view hay, std::string_view needle) { return contains_any(hay, needle); }

std::string merge_patch(std::string_view a, std::string_view b) {
  if (kind(b) != '{')
    return minify(b);
  std::vector<std::pair<std::string, std::string>> m;
  each(a, [&](std::string k, std::string_view v) {
    if (kind(a) == '{')
      m.emplace_back(std::move(k), std::string(v));
    return true;
  });
  each(b, [&](std::string k, std::string_view v) {
    auto it = std::find_if(m.begin(), m.end(), [&](const auto& x) { return x.first == k; });
    if (v == "null") {
      if (it != m.end())
        m.erase(it);
    } else if (it != m.end()) {
      it->second = merge_patch(it->second, v);
    } else {
      m.emplace_back(std::move(k), merge_patch("{}", v));
    }
    return true;
  });
  std::string out = "{";
  for (size_t i = 0; i < m.size(); ++i) {
    if (i)
      out += ',';
    put_string(out, m[i].first);
    out += ':';
    out += minify(m[i].second);
  }
  return out + "}";
}

} // namespace json

namespace {
std::optional<std::string> text_or_null(std::optional<std::string_view> v) {
  if (!v)
    return std::nullopt;
  return json::minify(*v);
}
} // namespace

std::optional<std::string> json_extract_f::operator()(std::string_view j, std::string_view path) const {
  return text_or_null(json::find(json::check(j), json::cached_path(path)));
}
std::optional<std::string> json_extract_f::operator()(std::string_view j, int64_t i) const {
  return text_or_null(json::find_index(json::check(j), i));
}
JsonList json_extract_f::operator()(std::string_view j, const JsonList& paths) const {
  std::string_view v = json::check(j);
  JsonList out;
  for (const auto& p : paths)
    out.v.push_back(p ? text_or_null(json::find(v, json::parse_path(*p))) : std::nullopt);
  return out;
}
std::optional<std::string> json_extract_string_f::operator()(std::string_view j, std::string_view path) const {
  auto v = json::find(json::check(j), json::cached_path(path));
  return v ? json::as_text(*v) : std::nullopt;
}
std::optional<std::string> json_extract_string_f::operator()(std::string_view j, int64_t i) const {
  auto v = json::find_index(json::check(j), i);
  return v ? json::as_text(*v) : std::nullopt;
}
JsonList json_extract_string_f::operator()(std::string_view j, const JsonList& paths) const {
  std::string_view v = json::check(j);
  JsonList out;
  for (const auto& p : paths) {
    std::optional<std::string_view> x;
    if (p)
      x = json::find(v, json::parse_path(*p));
    out.v.push_back(x ? json::as_text(*x) : std::nullopt);
  }
  return out;
}
JsonList json_extract_all_f::operator()(std::string_view j, std::string_view path) const {
  std::vector<std::string_view> found;
  json::select(json::check(j), json::cached_path(path).segs, 0, found);
  JsonList out;
  for (auto v : found)
    out.v.push_back(json::minify(v));
  return out;
}
JsonList json_extract_string_all_f::operator()(std::string_view j, std::string_view path) const {
  std::vector<std::string_view> found;
  json::select(json::check(j), json::cached_path(path).segs, 0, found);
  JsonList out;
  for (auto v : found)
    out.v.push_back(json::as_text(v));
  return out;
}
bool json_exists_f::operator()(std::string_view j, std::string_view path) const {
  return json::find(json::check(j), json::cached_path(path)).has_value();
}
std::optional<std::string> json_type_f::operator()(std::string_view j) const {
  return std::string(json::type_of(json::check(j)));
}
std::optional<std::string> json_type_f::operator()(std::string_view j, std::string_view path) const {
  auto v = json::find(json::check(j), json::cached_path(path));
  if (!v)
    return std::nullopt;
  return std::string(json::type_of(*v));
}
namespace {
// json_structure: a value's shape, merged over array elements
// (conflicts are JSON).
struct Shape {
  enum K : uint8_t { Null, Bool, UBig, Big, Huge, Double, Str, Json, Arr, Obj } k = Null;
  std::unique_ptr<Shape> elem;                 // Arr
  std::vector<std::pair<std::string, Shape>> fields; // Obj (an empty one: JSON alone)
};
void merge(Shape& a, Shape&& b) {
  using K = Shape::K;
  if (b.k == K::Null)
    return;
  if (a.k == K::Null) {
    a = std::move(b);
    return;
  }
  auto num = [](K k) { return k == K::UBig || k == K::Big || k == K::Huge || k == K::Double; };
  if (a.k == K::Json || b.k == K::Json) {
    a = Shape{K::Json, nullptr, {}};
  } else if (num(a.k) && num(b.k)) {
    if (a.k != b.k)
      a.k = a.k == K::Double || b.k == K::Double ? K::Double : K::Huge;
  } else if (a.k != b.k) {
    a = Shape{K::Json, nullptr, {}};
  } else if (a.k == K::Arr) {
    merge(*a.elem, std::move(*b.elem));
  } else if (a.k == K::Obj) {
    for (auto& [k, v] : b.fields) {
      auto it = std::find_if(a.fields.begin(), a.fields.end(), [&](auto& f) { return f.first == k; });
      if (it == a.fields.end())
        a.fields.emplace_back(std::move(k), std::move(v));
      else
        merge(it->second, std::move(v));
    }
  }
}
Shape shape_of(std::string_view v) {
  using K = Shape::K;
  Shape s;
  const char* p = v.data();
  const char* e = p + v.size();
  if (v[0] == '[') {
    s.k = K::Arr;
    s.elem = std::make_unique<Shape>();
    p = json::ws(p + 1, e);
    while (p < e && *p != ']') {
      const char* q = json::skip(p, e);
      merge(*s.elem, shape_of(std::string_view(p, size_t(q - p))));
      p = json::ws(q, e);
      if (p < e && *p == ',')
        p = json::ws(p + 1, e);
    }
  } else if (v[0] == '{') {
    s.k = K::Obj;
    p = json::ws(p + 1, e);
    while (p < e && *p == '"') {
      std::string k = json::str(p, e);
      p = json::ws(p, e);
      if (p < e && *p == ':')
        p = json::ws(p + 1, e);
      const char* q = json::skip(p, e);
      Shape f = shape_of(std::string_view(p, size_t(q - p)));
      auto it = std::find_if(s.fields.begin(), s.fields.end(), [&](auto& x) { return x.first == k; });
      if (it == s.fields.end())
        s.fields.emplace_back(std::move(k), std::move(f));
      else
        merge(it->second, std::move(f));
      p = json::ws(q, e);
      if (p < e && *p == ',')
        p = json::ws(p + 1, e);
    }
  } else {
    std::string_view t = json::type_of(v);
    s.k = t == "VARCHAR" ? K::Str : t == "BOOLEAN" ? K::Bool : t == "UBIGINT" ? K::UBig
        : t == "BIGINT" ? K::Big : t == "DOUBLE" ? K::Double : K::Null;
  }
  return s;
}
void put_shape(std::string& o, const Shape& s) {
  static const char* names[] = {"NULL", "BOOLEAN", "UBIGINT", "BIGINT", "HUGEINT", "DOUBLE", "VARCHAR", "JSON"};
  if (s.k == Shape::Arr) {
    o += '[';
    put_shape(o, *s.elem);
    o += ']';
  } else if (s.k == Shape::Obj && !s.fields.empty()) {
    o += '{';
    for (size_t i = 0; i < s.fields.size(); ++i) {
      if (i)
        o += ',';
      json::put_string(o, s.fields[i].first);
      o += ':';
      put_shape(o, s.fields[i].second);
    }
    o += '}';
  } else {
    o += '"';
    o += s.k == Shape::Obj ? "JSON" : names[s.k];
    o += '"';
  }
}
} // namespace
std::string json_structure_f::operator()(std::string_view j) const {
  std::string o;
  put_shape(o, shape_of(json::check(j)));
  return o;
}

namespace {
uint64_t array_len(std::string_view v) {
  if (v.empty() || v[0] != '[')
    return 0;
  uint64_t n = 0;
  const char* p = v.data();
  const char* e = p + v.size();
  p = json::ws(p + 1, e);
  while (p < e && *p != ']') {
    const char* q = json::skip(p, e);
    if (!q)
      break;
    ++n;
    p = json::ws(q, e);
    if (p < e && *p == ',')
      p = json::ws(p + 1, e);
  }
  return n;
}
JsonList keys_of(std::string_view v) {
  JsonList out;
  if (v.empty() || v[0] != '{')
    return out;
  const char* p = v.data();
  const char* e = p + v.size();
  p = json::ws(p + 1, e);
  while (p < e && *p == '"') {
    out.v.push_back(json::str(p, e));
    p = json::ws(p, e);
    if (p < e && *p == ':')
      ++p;
    const char* q = json::skip(p, e);
    if (!q)
      break;
    p = json::ws(q, e);
    if (p < e && *p == ',')
      p = json::ws(p + 1, e);
  }
  return out;
}
} // namespace
std::optional<uint64_t> json_array_length_f::operator()(std::string_view j) const {
  return array_len(json::check(j));
}
std::optional<uint64_t> json_array_length_f::operator()(std::string_view j, std::string_view path) const {
  auto v = json::find(json::check(j), json::cached_path(path));
  if (!v)
    return std::nullopt;
  return array_len(*v);
}
std::optional<JsonList> json_keys_f::operator()(std::string_view j) const { return keys_of(json::check(j)); }
std::optional<JsonList> json_keys_f::operator()(std::string_view j, std::string_view path) const {
  auto v = json::find(json::check(j), json::cached_path(path));
  if (!v)
    return std::nullopt;
  return keys_of(*v);
}
bool json_contains_f::operator()(std::string_view a, std::string_view b) const {
  return json::contains(json::check(a), json::check(b));
}
std::string json_group_object_f::operator()(const JsonList& k, const JsonList& v) const {
  std::string out = "{";
  for (size_t i = 0; i < k.size(); ++i) {
    if (i)
      out += ',';
    if (!k[i])
      fail("Invalid Input Error: json_group_object() keys can not be NULL");
    json::put_string(out, *k[i]);
    out += ':';
    out += i < v.size() && v[i] ? *v[i] : std::string("null");
  }
  return out + "}";
}

namespace {
struct Pq {
  void* (*connectdb)(const char*);
  int (*status)(const void*);
  char* (*error_message)(const void*);
  void (*finish)(void*);
  void* (*exec)(void*, const char*);
  int (*result_status)(const void*);
  char* (*result_error)(const void*);
  void (*clear)(void*);
  int (*get_copy_data)(void*, char**, int);
  void* (*get_result)(void*);
  void (*freemem)(void*);
};

const Pq& libpq() {
  static const Pq api = [] {
    void* h = load_lib({"libpq.so.5", "libpq.so", "libpq.5.dylib", "libpq.dylib"});
    if (!h)
      fail("reading PostgreSQL databases needs libpq, which is not installed");
    Pq a;
    auto sym = [&](auto& f, const char* n) {
      void* p = dlsym(h, n);
      if (!p)
        fail(std::string("libpq is missing ") + n);
      f = reinterpret_cast<std::remove_reference_t<decltype(f)>>(p);
    };
    sym(a.connectdb, "PQconnectdb");
    sym(a.status, "PQstatus");
    sym(a.error_message, "PQerrorMessage");
    sym(a.finish, "PQfinish");
    sym(a.exec, "PQexec");
    sym(a.result_status, "PQresultStatus");
    sym(a.result_error, "PQresultErrorMessage");
    sym(a.clear, "PQclear");
    sym(a.get_copy_data, "PQgetCopyData");
    sym(a.get_result, "PQgetResult");
    sym(a.freemem, "PQfreemem");
    return a;
  }();
  return api;
}

std::string pq_trim(const char* m) {
  std::string s = m ? m : "";
  while (!s.empty() && (s.back() == '\n' || s.back() == ' '))
    s.pop_back();
  return s;
}
} // namespace

PgReader::PgReader(const char* conninfo, const char* sql, std::initializer_list<ColSpec> cols) {
  const Pq& q = libpq();
  for (const ColSpec& c : cols) {
    names_.emplace_back(c.name);
    kinds_.emplace_back(c.kind);
  }
  fields_.resize(names_.size());
  unescaped_.resize(names_.size());
  null_.resize(names_.size());
  conn_ = q.connectdb(conninfo);
  if (!conn_ || q.status(conn_) != 0 /* CONNECTION_OK */)
    fail("IO Error: Unable to connect to Postgres: " + pq_trim(conn_ ? q.error_message(conn_) : "out of memory"));
  // Values as the reader expects them, whatever the server's defaults.
  void* r = q.exec(conn_, "SET client_encoding = 'UTF8'; SET DateStyle = 'ISO'; SET TimeZone = 'UTC'; "
                          "SET IntervalStyle = 'postgres'; SET extra_float_digits = 3; "
                          "SET bytea_output = 'hex'");
  if (q.result_status(r) != 1 /* PGRES_COMMAND_OK */) {
    std::string m = pq_trim(q.result_error(r));
    q.clear(r);
    fail("PostgreSQL: " + m);
  }
  q.clear(r);
  r = q.exec(conn_, sql);
  if (q.result_status(r) != 3 /* PGRES_COPY_OUT */) {
    std::string m = pq_trim(q.result_error(r));
    q.clear(r);
    fail("PostgreSQL: " + m);
  }
  q.clear(r);
}

PgReader::~PgReader() {
  if (base_)
    return;
  const Pq& q = libpq();
  if (row_)
    q.freemem(row_);
  if (conn_)
    q.finish(conn_);
}

bool PgReader::has_column(std::string_view name) const {
  for (const auto& n : names_)
    if (iequals(n, name))
      return true;
  return false;
}

size_t PgReader::column(std::string_view name) {
  for (size_t i = 0; i < names_.size(); ++i)
    if (names_[i] == name)
      return i;
  for (size_t i = 0; i < names_.size(); ++i)
    if (iequals(names_[i], name))
      return i;
  fail("PostgreSQL: no column \"" + std::string(name) + "\"");
}

bool PgReader::step() {
  const Pq& q = libpq();
  if (row_) {
    q.freemem(row_);
    row_ = nullptr;
  }
  int n = q.get_copy_data(conn_, &row_, 0);
  if (n == -1) {
    void* r = q.get_result(conn_);
    bool ok = q.result_status(r) == 1;
    std::string m = ok ? "" : pq_trim(q.result_error(r));
    q.clear(r);
    while ((r = q.get_result(conn_)))
      q.clear(r);
    if (!ok)
      fail("PostgreSQL: " + m);
    return false;
  }
  if (n < 0)
    fail("PostgreSQL: " + pq_trim(q.error_message(conn_)));
  if (fields_.empty())
    return true; // only rows are counted
  // One row: tab-separated fields, `\N` for NULL, backslash escapes.
  std::string_view line(row_, size_t(n));
  if (!line.empty() && line.back() == '\n')
    line.remove_suffix(1);
  size_t f = 0, start = 0;
  for (size_t i = 0; i <= line.size(); ++i) {
    if (i < line.size() && line[i] != '\t')
      continue;
    if (f >= fields_.size())
      fail("PostgreSQL: unexpected number of columns");
    std::string_view v = line.substr(start, i - start);
    null_[f] = v == "\\N";
    if (!null_[f] && v.find('\\') != std::string_view::npos) {
      std::string& u = unescaped_[f];
      u.clear();
      for (size_t j = 0; j < v.size(); ++j) {
        char c = v[j];
        if (c != '\\' || j + 1 == v.size()) {
          u += c;
          continue;
        }
        c = v[++j];
        switch (c) {
        case 'b': u += '\b'; break;
        case 'f': u += '\f'; break;
        case 'n': u += '\n'; break;
        case 'r': u += '\r'; break;
        case 't': u += '\t'; break;
        case 'v': u += '\v'; break;
        case 'x': {
          int x = 0, d = 0;
          while (d < 2 && j + 1 < v.size() && std::isxdigit((unsigned char)v[j + 1])) {
            char h = v[++j];
            x = x * 16 + (h <= '9' ? h - '0' : (h | 32) - 'a' + 10);
            ++d;
          }
          u += char(x);
          break;
        }
        default:
          if (c >= '0' && c <= '7') {
            int x = c - '0';
            for (int d = 1; d < 3 && j + 1 < v.size() && v[j + 1] >= '0' && v[j + 1] <= '7'; ++d)
              x = x * 8 + (v[++j] - '0');
            u += char(x);
          } else {
            u += c;
          }
        }
      }
      v = u;
    }
    fields_[f++] = v;
    start = i + 1;
  }
  if (f != fields_.size())
    fail("PostgreSQL: unexpected number of columns");
  return true;
}

Interval PgReader::interval(std::string_view s, bool& ok) {
  Interval out;
  int64_t v[3];
  size_t p = 0;
  for (int k = 0; k < 3; ++k) {
    size_t e = s.find(' ', p);
    if (e == std::string_view::npos)
      e = s.size();
    if (!parse_int(s.substr(p, e - p), v[k]))
      return out;
    p = e + 1;
  }
  out.months = int32_t(v[0]);
  out.days = int32_t(v[1]);
  out.micros = v[2];
  ok = true;
  return out;
}

std::string PgReader::hex_bytes(std::string_view hex) {
  // bytea as `encode(x, 'hex')`: the bytes.
  if (hex.size() >= 2 && hex[0] == '\\' && hex[1] == 'x')
    hex.remove_prefix(2);
  auto nib = [](char h) { return h <= '9' ? h - '0' : (h | 32) - 'a' + 10; };
  std::string out;
  for (size_t i = 0; i + 1 < hex.size(); i += 2)
    out += char(nib(hex[i]) * 16 + nib(hex[i + 1]));
  return out;
}

namespace {
struct MyApi {
  void* (*init)(void*);
  void* (*connect)(void*, const char*, const char*, const char*, const char*, unsigned, const char*,
                   unsigned long);
  const char* (*error)(void*);
  int (*query)(void*, const char*, unsigned long);
  void* (*use_result)(void*);
  char** (*fetch_row)(void*);
  unsigned long* (*lengths)(void*);
  unsigned (*num_fields)(void*);
  void (*free_result)(void*);
  void (*close)(void*);
};

const MyApi& libmysql() {
  static const MyApi api = [] {
    void* h = load_lib({"libmariadb.so.3", "libmariadb.so", "libmysqlclient.so.24", "libmysqlclient.so.21",
                        "libmysqlclient.so", "libmariadb.dylib"});
    if (!h)
      fail("reading MySQL databases needs the MariaDB or MySQL client library (libmariadb), which is not "
           "installed");
    MyApi a;
    auto sym = [&](auto& f, const char* n) {
      void* p = dlsym(h, n);
      if (!p)
        fail(std::string("the MySQL client library is missing ") + n);
      f = reinterpret_cast<std::remove_reference_t<decltype(f)>>(p);
    };
    sym(a.init, "mysql_init");
    sym(a.connect, "mysql_real_connect");
    sym(a.error, "mysql_error");
    sym(a.query, "mysql_real_query");
    sym(a.use_result, "mysql_use_result");
    sym(a.fetch_row, "mysql_fetch_row");
    sym(a.lengths, "mysql_fetch_lengths");
    sym(a.num_fields, "mysql_num_fields");
    sym(a.free_result, "mysql_free_result");
    sym(a.close, "mysql_close");
    return a;
  }();
  return api;
}
} // namespace

namespace {
struct IcuApi {
  void* (*open)(const char*, int*);
  void (*set_attribute)(void*, int, int, int*);
  int32_t (*sort_key)(const void*, const uint16_t*, int32_t, uint8_t*, int32_t);
  // From libicuuc.
  const void* (*nfc_instance)(int*);
  int32_t (*normalize)(const void*, const uint16_t*, int32_t, uint16_t*, int32_t, int*);
};

const IcuApi& libicu() {
  static const IcuApi api = [] {
    // The library's version also suffixes its symbols (ucol_open_78).
    void* h = nullptr;
    int ver = 0;
    for (int v = 99; v >= 50 && !h; --v) {
      std::string n = "libicui18n.so." + std::to_string(v);
      if ((h = dlopen(n.c_str(), RTLD_NOW | RTLD_LOCAL)))
        ver = v;
    }
    if (!h)
      h = load_lib({"libicui18n.so", "libicui18n.dylib"});
    void* uc = ver ? dlopen(("libicuuc.so." + std::to_string(ver)).c_str(), RTLD_NOW | RTLD_LOCAL)
                   : load_lib({"libicuuc.so", "libicuuc.dylib"});
    if (!h || !uc)
      fail("ICU collations need the ICU library (libicu), which is not installed");
    IcuApi a;
    auto sym = [&](void* lib, auto& f, const char* n) {
      void* p = nullptr;
      if (ver)
        p = dlsym(lib, (std::string(n) + "_" + std::to_string(ver)).c_str());
      for (int v = 99; !p && v >= 50; --v)
        p = dlsym(lib, (std::string(n) + "_" + std::to_string(v)).c_str());
      if (!p)
        p = dlsym(lib, n);
      if (!p)
        fail(std::string("the ICU library is missing ") + n);
      f = reinterpret_cast<std::remove_reference_t<decltype(f)>>(p);
    };
    sym(h, a.open, "ucol_open");
    sym(h, a.set_attribute, "ucol_setAttribute");
    sym(h, a.sort_key, "ucol_getSortKey");
    sym(uc, a.nfc_instance, "unorm2_getNFCInstance");
    sym(uc, a.normalize, "unorm2_normalize");
    return a;
  }();
  return api;
}
// UTF-8 to UTF-16 (into `u`).
void to_utf16(std::string_view s, std::vector<uint16_t>& u) {
  u.clear();
  for (size_t i = 0; i < s.size();) {
    unsigned char c = s[i];
    int n = c < 0x80 ? 0 : c >= 0xF0 ? 3 : c >= 0xE0 ? 2 : 1;
    uint32_t cp = n == 0 ? c : c & (0x3F >> n);
    for (int k = 1; k <= n && i + k < s.size(); ++k)
      cp = cp << 6 | (s[i + k] & 0x3F);
    i += n + 1;
    if (cp >= 0x10000) {
      cp -= 0x10000;
      u.push_back(uint16_t(0xD800 + (cp >> 10)));
      u.push_back(uint16_t(0xDC00 + (cp & 0x3FF)));
    } else {
      u.push_back(uint16_t(cp));
    }
  }
}

void append_utf8(std::string& out, uint32_t cp) {
  if (cp < 0x80) {
    out += char(cp);
  } else if (cp < 0x800) {
    out += char(0xC0 | (cp >> 6));
    out += char(0x80 | (cp & 0x3F));
  } else if (cp < 0x10000) {
    out += char(0xE0 | (cp >> 12));
    out += char(0x80 | ((cp >> 6) & 0x3F));
    out += char(0x80 | (cp & 0x3F));
  } else {
    out += char(0xF0 | (cp >> 18));
    out += char(0x80 | ((cp >> 12) & 0x3F));
    out += char(0x80 | ((cp >> 6) & 0x3F));
    out += char(0x80 | (cp & 0x3F));
  }
}

// UTF-16 to UTF-8.
std::string from_utf16(const uint16_t* u, size_t n) {
  std::string out;
  out.reserve(n);
  for (size_t i = 0; i < n; ++i) {
    uint32_t cp = u[i];
    if (cp >= 0xD800 && cp < 0xDC00 && i + 1 < n)
      cp = 0x10000 + ((cp - 0xD800) << 10) + (u[++i] - 0xDC00);
    append_utf8(out, cp);
  }
  return out;
}
} // namespace

std::string coll_nfc_f::operator()(std::string_view s) const {
  bool ascii = true;
  for (char c : s)
    ascii &= (unsigned char)c < 0x80;
  if (ascii)
    return std::string(s);
  const IcuApi& icu = libicu();
  int status = 0;
  static const void* nfc = icu.nfc_instance(&status);
  if (!nfc)
    fail("ICU: no NFC normalizer");
  thread_local std::vector<uint16_t> u, out;
  to_utf16(s, u);
  out.resize(u.size() + 16);
  for (;;) {
    status = 0;
    int32_t n = icu.normalize(nfc, u.data(), int32_t(u.size()), out.data(), int32_t(out.size()), &status);
    if (status == 15) { // U_BUFFER_OVERFLOW_ERROR
      out.resize(size_t(n));
      continue;
    }
    if (status > 0)
      fail("ICU: cannot normalize a string to NFC");
    return from_utf16(out.data(), size_t(n));
  }
}

std::string coll_icu_f::operator()(std::string_view s, std::string_view locale) const {
  const IcuApi& icu = libicu();
  // One collator per locale, shared (ucol_getSortKey is thread safe).
  static std::mutex mu;
  static std::map<std::string, void*, std::less<>> open;
  void* coll;
  {
    std::lock_guard lock(mu);
    auto it = open.find(locale);
    if (it == open.end()) {
      int status = 0;
      bool noaccent = locale == "icu_noaccent";
      void* c = icu.open(noaccent ? "" : std::string(locale).c_str(), &status);
      if (!c || status > 0)
        fail("ICU: cannot open the collation " + std::string(locale));
      if (noaccent) {
        // Primary strength (no accents) plus the case level: DuckDB's
        // ICU_NOACCENT.
        icu.set_attribute(c, 5 /* UCOL_STRENGTH */, 0 /* UCOL_PRIMARY */, &status);
        icu.set_attribute(c, 3 /* UCOL_CASE_LEVEL */, 17 /* UCOL_ON */, &status);
      }
      it = open.emplace(std::string(locale), c).first;
    }
    coll = it->second;
  }
  thread_local std::vector<uint16_t> u;
  to_utf16(s, u);
  std::string key(u.size() * 4 + 16, '\0');
  for (;;) {
    int32_t n = icu.sort_key(coll, u.data(), int32_t(u.size()), reinterpret_cast<uint8_t*>(key.data()),
                             int32_t(key.size()));
    if (n <= int32_t(key.size())) {
      key.resize(n > 0 ? size_t(n - 1) : 0); // without the trailing 0
      return key;
    }
    key.resize(size_t(n));
  }
}

namespace {
struct DuckApi {
  int (*open_ext)(const char*, void**, void*, char**);
  int (*create_config)(void**);
  int (*set_config)(void*, const char*, const char*);
  void (*destroy_config)(void**);
  int (*connect)(void*, void**);
  int (*query)(void*, const char*, void*);
  const char* (*result_error)(void*);
  void (*destroy_result)(void*);
  void (*disconnect)(void**);
  void (*close)(void**);
  void (*free)(void*);
  char* (*value_varchar)(void*, uint64_t, uint64_t);
  uint64_t (*row_count)(void*);
};

const DuckApi& libduckdb() {
  static const DuckApi api = [] {
    const char* env = std::getenv("CASTQL_LIBDUCKDB");
    void* h = env && *env ? load_lib({env}) : load_lib({"libduckdb.so", "libduckdb.dylib"});
    if (!h)
      fail("reading DuckDB database files needs DuckDB's library, libduckdb (install it, or set "
           "CASTQL_LIBDUCKDB to its path)");
    DuckApi a;
    auto sym = [&](auto& f, const char* n) {
      void* p = dlsym(h, n);
      if (!p)
        fail(std::string("libduckdb is missing ") + n);
      f = reinterpret_cast<std::remove_reference_t<decltype(f)>>(p);
    };
    sym(a.open_ext, "duckdb_open_ext");
    sym(a.create_config, "duckdb_create_config");
    sym(a.set_config, "duckdb_set_config");
    sym(a.destroy_config, "duckdb_destroy_config");
    sym(a.connect, "duckdb_connect");
    sym(a.query, "duckdb_query");
    sym(a.result_error, "duckdb_result_error");
    sym(a.destroy_result, "duckdb_destroy_result");
    sym(a.disconnect, "duckdb_disconnect");
    sym(a.close, "duckdb_close");
    sym(a.free, "duckdb_free");
    sym(a.value_varchar, "duckdb_value_varchar");
    sym(a.row_count, "duckdb_row_count");
    return a;
  }();
  return api;
}

std::mutex duck_mu;
std::deque<std::string> duck_files; // removed at exit (references stay valid)
std::string duck_dir;
} // namespace

const std::string& duckdb_export(const char* path, const char* sql) {
  const DuckApi& d = libduckdb();
  std::lock_guard lock(duck_mu);
  if (duck_dir.empty()) {
    const char* tmp = std::getenv("TMPDIR");
    std::string t = std::string(tmp && *tmp ? tmp : "/tmp") + "/castql-duckdb-XXXXXX";
    if (!::mkdtemp(t.data()))
      fail("cannot create a temporary directory in " + std::string(tmp && *tmp ? tmp : "/tmp"));
    duck_dir = t;
    std::atexit([] {
      for (const auto& f : duck_files)
        ::unlink(f.c_str());
      ::rmdir(duck_dir.c_str());
    });
  }
  std::string out = duck_dir + "/" + std::to_string(duck_files.size()) + ".parquet";
  void* cfg = nullptr;
  if (d.create_config(&cfg) != 0)
    fail("DuckDB: out of memory");
  d.set_config(cfg, "access_mode", "READ_ONLY");
  void* db = nullptr;
  char* err = nullptr;
  int rc = d.open_ext(path, &db, cfg, &err);
  d.destroy_config(&cfg);
  if (rc != 0) {
    std::string m = err ? err : "unknown error";
    if (err)
      d.free(err);
    fail(std::string(path) + ": " + m);
  }
  void* conn = nullptr;
  if (d.connect(db, &conn) != 0)
    fail(std::string(path) + ": could not connect");
  std::string q = "COPY (" + std::string(sql) + ") TO '" + out + "' (FORMAT parquet)";
  alignas(16) unsigned char res[64] = {}; // duckdb_result (six words)
  if (d.query(conn, q.c_str(), res) != 0) {
    const char* e = d.result_error(res);
    std::string m = e ? e : "unknown error";
    d.destroy_result(res);
    fail("DuckDB: " + m);
  }
  d.destroy_result(res);
  d.disconnect(&conn);
  d.close(&db);
  duck_files.push_back(out);
  return duck_files.back();
}

const std::string& env_text(const char* tmpl) {
  static std::mutex mu;
  static std::deque<std::string> texts; // references stay valid
  std::string out;
  for (const char* p = tmpl; *p; ++p) {
    if (p[0] == '$' && p[1] == '$') {
      out += '$';
      ++p;
    } else if (p[0] == '$' && p[1] == '{') {
      const char* end = std::strchr(p + 2, '}');
      if (!end)
        fail(std::string("internal: bad connection template ") + tmpl);
      std::string name(p + 2, end);
      const char* v = std::getenv(name.c_str());
      if (!v)
        fail("environment variable " + name +
             " is not set (a connection string reads it, as env_var() did when the program was "
             "compiled)");
      out += v;
      p = end;
    } else {
      out += *p;
    }
  }
  std::lock_guard lock(mu);
  texts.push_back(std::move(out));
  return texts.back();
}

void duckdb_execute(const char* path, const std::vector<std::pair<std::string, std::string>>& drops,
                    const std::string& sql) {
  const DuckApi& d = libduckdb();
  void* db = nullptr;
  char* err = nullptr;
  if (d.open_ext(path, &db, nullptr, &err) != 0) {
    std::string m = err ? err : "unknown error";
    if (err)
      d.free(err);
    fail(std::string(path) + ": " + m);
  }
  void* conn = nullptr;
  if (d.connect(db, &conn) != 0)
    fail(std::string(path) + ": could not connect");
  auto lit = [](const std::string& s) {
    std::string o = "'";
    for (char c : s)
      o += c == '\'' ? std::string("''") : std::string(1, c);
    return o + "'";
  };
  auto ident = [](const std::string& s) {
    std::string o = "\"";
    for (char c : s)
      o += c == '"' ? std::string("\"\"") : std::string(1, c);
    return o + "\"";
  };
  // Drops the objects about to be replaced, whichever kind they are (DuckDB
  // does not replace a view with a table, or the reverse).
  std::string all = "BEGIN;\n";
  for (const auto& [schema, name] : drops) {
    std::string q = "SELECT table_type FROM information_schema.tables WHERE table_schema = " +
                    lit(schema) + " AND table_name = " + lit(name);
    alignas(16) unsigned char r[64] = {};
    if (d.query(conn, q.c_str(), r) == 0 && d.row_count(r) > 0) {
      char* t = d.value_varchar(r, 0, 0);
      std::string type = t ? t : "";
      if (t)
        d.free(t);
      all += std::string(type == "VIEW" ? "DROP VIEW " : "DROP TABLE ") + ident(schema) + "." +
             ident(name) + ";\n";
    }
    d.destroy_result(r);
  }
  all += sql + "\nCOMMIT;\n";
  alignas(16) unsigned char res[64] = {}; // duckdb_result (six words)
  if (d.query(conn, all.c_str(), res) != 0) {
    const char* e = d.result_error(res);
    std::string m = e ? e : "unknown error";
    d.destroy_result(res);
    d.disconnect(&conn);
    d.close(&db);
    fail(std::string(path) + ": " + m);
  }
  d.destroy_result(res);
  d.disconnect(&conn);
  d.close(&db);
}

std::string json_serialize_sql_f::operator()(std::string_view sql) const {
  const DuckApi& d = libduckdb();
  static void* conn = [&] {
    void* db = nullptr;
    void* c = nullptr;
    if (d.open_ext(nullptr, &db, nullptr, nullptr) != 0 || d.connect(db, &c) != 0)
      fail("DuckDB: cannot open an in-memory database");
    return c;
  }();
  std::lock_guard lock(duck_mu);
  std::string q = "SELECT json_serialize_sql('";
  for (char c : sql)
    q += c == '\'' ? std::string("''") : std::string(1, c);
  q += "')";
  alignas(16) unsigned char res[64] = {};
  if (d.query(conn, q.c_str(), res) != 0) {
    const char* e = d.result_error(res);
    std::string m = e ? e : "unknown error";
    d.destroy_result(res);
    fail(m);
  }
  char* v = d.value_varchar(res, 0, 0);
  std::string out = v ? v : "";
  if (v)
    d.free(v);
  d.destroy_result(res);
  return out;
}

MyReader::MyReader(const char* conninfo, const char* sql, std::initializer_list<ColSpec> cols) {
  const MyApi& m = libmysql();
  for (const ColSpec& c : cols) {
    names_.emplace_back(c.name);
    kinds_.emplace_back(c.kind);
  }
  fields_.resize(names_.size());
  times_.resize(names_.size());
  null_.resize(names_.size());
  // `key=value` pairs, as DuckDB's mysql extension reads them.
  std::string host, user, pw, db, sock;
  bool has_host = false, has_user = false, has_pw = false, has_db = false, has_sock = false;
  unsigned port = 0;
  std::string_view s(conninfo);
  while (!s.empty()) {
    size_t b = s.find_first_not_of(" \t\n");
    if (b == s.npos)
      break;
    s.remove_prefix(b);
    size_t e = s.find_first_of(" \t\n");
    std::string_view part = s.substr(0, e);
    s.remove_prefix(e == s.npos ? s.size() : e);
    size_t eq = part.find('=');
    if (eq == part.npos)
      continue;
    std::string k(part.substr(0, eq)), v(part.substr(eq + 1));
    for (char& c : k)
      c = char(std::tolower((unsigned char)c));
    if (k == "host")
      host = v, has_host = true;
    else if (k == "user")
      user = v, has_user = true;
    else if (k == "passwd" || k == "password")
      pw = v, has_pw = true;
    else if (k == "db" || k == "database")
      db = v, has_db = true;
    else if (k == "socket")
      sock = v, has_sock = true;
    else if (k == "port")
      port = unsigned(std::strtoul(v.c_str(), nullptr, 10));
  }
  conn_ = m.init(nullptr);
  if (!conn_)
    fail("MySQL: out of memory");
  if (!m.connect(conn_, has_host ? host.c_str() : nullptr, has_user ? user.c_str() : nullptr,
                 has_pw ? pw.c_str() : nullptr, has_db ? db.c_str() : nullptr, port,
                 has_sock ? sock.c_str() : nullptr, 0))
  {
    // As DuckDB words it, but without the password.
    std::string shown = conninfo;
    if (has_pw && !pw.empty())
      for (size_t at; (at = shown.find(pw)) != std::string::npos;)
        shown.replace(at, pw.size(), "***");
    fail("IO Error: Failed to connect to MySQL database with parameters \"" + shown + "\": " +
         m.error(conn_));
  }
  auto run = [&](std::string_view q) {
    if (m.query(conn_, q.data(), (unsigned long)q.size()) != 0)
      fail(std::string("MySQL: ") + m.error(conn_));
  };
  run("SET NAMES utf8mb4");
  run(sql);
  res_ = m.use_result(conn_);
  if (!res_)
    fail(std::string("MySQL: ") + m.error(conn_));
}

MyReader::~MyReader() {
  if (base_)
    return;
  const MyApi& m = libmysql();
  if (res_)
    m.free_result(res_);
  if (conn_)
    m.close(conn_);
}

bool MyReader::has_column(std::string_view name) const {
  for (const auto& n : names_)
    if (iequals(n, name))
      return true;
  return false;
}

size_t MyReader::column(std::string_view name) {
  for (size_t i = 0; i < names_.size(); ++i)
    if (names_[i] == name)
      return i;
  for (size_t i = 0; i < names_.size(); ++i)
    if (iequals(names_[i], name))
      return i;
  fail("MySQL: no column \"" + std::string(name) + "\"");
}

bool MyReader::step() {
  const MyApi& m = libmysql();
  char** row = m.fetch_row(res_);
  if (!row) {
    if (*m.error(conn_))
      fail(std::string("MySQL: ") + m.error(conn_));
    return false;
  }
  unsigned long* lens = m.lengths(res_);
  for (size_t i = 0; i < names_.size(); ++i) {
    null_[i] = row[i] == nullptr;
    fields_[i] = null_[i] ? std::string_view() : std::string_view(row[i], lens[i]);
    if (null_[i])
      continue;
    char k = kinds_[i][0];
    if (k == 'z' && fields_[i].starts_with("0000-00-00")) {
      null_[i] = true; // a zero date
    } else if (k == 't' && fields_[i].find('.') != std::string_view::npos) {
      std::string& t = times_[i];
      t.assign(fields_[i]);
      while (t.back() == '0')
        t.pop_back();
      if (t.back() == '.')
        t.pop_back();
      fields_[i] = t;
    }
  }
  return true;
}

void MyReader::invalid(std::string_view s, const char* col) const {
  fail("Mismatch Type Error: MySQL: invalid value \"" + std::string(s) + "\" in column \"" + col + "\"");
}

void PgReader::invalid(std::string_view s, const char* col) const {
  fail("Mismatch Type Error: PostgreSQL: invalid value \"" + std::string(s) + "\" in column \"" + col + "\"");
}

SqliteReader::SqliteReader(const char* path, const char* table) : path_(path) {
  const Sqlite3& q = sqlite3();
  if (q.open(path, &db_, 1 /* SQLITE_OPEN_READONLY */, nullptr) != 0)
    fail(path_ + ": " + q.errmsg(db_));
  std::string t = table, sql = "SELECT * FROM \"";
  for (char c : t)
    sql += c == '"' ? std::string("\"\"") : std::string(1, c);
  sql += "\"";
  if (q.prepare(db_, sql.c_str(), -1, &stmt_, nullptr) != 0)
    fail(path_ + ": " + q.errmsg(db_));
  for (int i = 0, n = q.count(stmt_); i < n; ++i)
    names_.emplace_back(q.name(stmt_, i));
}

SqliteReader::~SqliteReader() {
  if (base_)
    return;
  const Sqlite3& q = sqlite3();
  if (stmt_)
    q.finalize(stmt_);
  if (db_)
    q.close(db_);
}

bool SqliteReader::has_column(std::string_view name) const {
  for (const auto& n : names_)
    if (iequals(n, name))
      return true;
  return false;
}

size_t SqliteReader::column(std::string_view name) {
  for (size_t i = 0; i < names_.size(); ++i)
    if (iequals(names_[i], name))
      return i;
  fail(path_ + ": no column \"" + std::string(name) + "\"");
}

bool SqliteReader::step() {
  int r = sqlite3().step(stmt_);
  if (r == 100 /* SQLITE_ROW */)
    return true;
  if (r != 101 /* SQLITE_DONE */)
    fail(path_ + ": " + sqlite3().errmsg(db_));
  return false;
}

int SqliteReader::type(size_t i) const { return sqlite3().type(stmt_, int(i)); }
int64_t SqliteReader::int64(size_t i) const { return sqlite3().int64(stmt_, int(i)); }
double SqliteReader::real(size_t i) const { return sqlite3().real(stmt_, int(i)); }

std::string_view SqliteReader::text(size_t i) const {
  const auto* p = reinterpret_cast<const char*>(sqlite3().text(stmt_, int(i)));
  return {p ? p : "", size_t(sqlite3().bytes(stmt_, int(i)))};
}

void SqliteReader::invalid(std::string_view s, const char* col) const {
  fail("Mismatch Type Error: " + path_ + ": invalid value \"" + std::string(s) + "\" in column \"" + col + "\"");
}

namespace {
bool pq_is_list(const SchemaEl& e) { return e.logical == 3 || e.conv == 3; }
bool pq_is_map(const SchemaEl& e) { return e.logical == 2 || e.conv == 1 || e.conv == 2; }

struct TNode {
  const SchemaEl* el;
  std::vector<TNode> kids;
};

TNode pq_tree(const std::vector<SchemaEl>& s, size_t& pos, const std::string& path) {
  if (pos >= s.size())
    corrupt(path, "truncated schema");
  TNode t{&s[pos++], {}};
  for (int32_t i = 0; i < t.el->children; ++i)
    t.kids.push_back(pq_tree(s, pos, path));
  return t;
}

// The normalized node of `t` (as src/parquet.rs's `nested_base` reads
// it); `leaves` gets each leaf's (definition, repetition) maximum.
pq::Node pq_node(const TNode& t, int16_t def, int16_t rep, uint32_t& leaf,
                 std::vector<std::pair<int16_t, int16_t>>& leaves, const std::string& path,
                 bool elem_self = false) {
  const SchemaEl& e = *t.el;
  pq::Node n;
  n.leaf0 = leaf;
  if (e.rep == 2 && !elem_self) {
    // A bare repeated field: a list of its (required) self.
    n.kind = pq::Node::List;
    n.def = def;
    n.rdef = int16_t(def + 1);
    n.rep = int16_t(rep + 1);
    n.kids.push_back(pq_node(t, n.rdef, n.rep, leaf, leaves, path, true));
    n.nleaf = leaf - n.leaf0;
    return n;
  }
  n.opt = e.rep == 1 && !elem_self;
  n.def = int16_t(def + (n.opt ? 1 : 0));
  if (t.kids.empty()) {
    n.kind = pq::Node::Leaf;
    leaves.emplace_back(n.def, rep);
    ++leaf;
  } else if (pq_is_list(e) || pq_is_map(e)) {
    if (t.kids.size() != 1 || t.kids[0].el->rep != 2)
      corrupt(path, "LIST or MAP group without one repeated child");
    const TNode& r = t.kids[0];
    n.rdef = int16_t(n.def + 1);
    n.rep = int16_t(rep + 1);
    if (pq_is_list(e)) {
      n.kind = pq::Node::List;
      bool two = r.kids.empty() || r.kids.size() > 1 || r.el->name == "array" ||
                 r.el->name == e.name + "_tuple";
      n.kids.push_back(two ? pq_node(r, n.rdef, n.rep, leaf, leaves, path, true)
                           : pq_node(r.kids[0], n.rdef, n.rep, leaf, leaves, path));
    } else {
      n.kind = pq::Node::Map;
      if (r.kids.empty() || r.kids.size() > 2)
        corrupt(path, "MAP key_value group without a key and a value");
      for (const TNode& k : r.kids)
        n.kids.push_back(pq_node(k, n.rdef, n.rep, leaf, leaves, path));
    }
  } else {
    n.kind = pq::Node::Struct;
    for (const TNode& k : t.kids)
      n.kids.push_back(pq_node(k, n.def, rep, leaf, leaves, path));
  }
  n.nleaf = leaf - n.leaf0;
  return n;
}
} // namespace

static pq::Column leaf_column(const SchemaEl& el, const std::string& name);

pq::Column ParquetReader::column_config(const pq::Column& b) {
  pq::Column c;
  c.name = b.name;
  c.phys = b.phys;
  c.kind = b.kind;
  c.unit = b.unit;
  c.type_len = b.type_len;
  c.scale = b.scale;
  c.optional = b.optional;
  c.nested = b.nested;
  c.max_def = b.max_def;
  c.max_rep = b.max_rep;
  c.nest = b.nest;
  return c;
}

bool ParquetReader::has_column(std::string_view name) const {
  for (const auto& lf : meta_->leaves)
    if (iequals(lf.top, name))
      return true;
  return false;
}

size_t ParquetReader::column(std::string_view name) {
  const auto& leaves = meta_->leaves;
  size_t found = SIZE_MAX;
  for (int pass = 0; pass < 2 && found == SIZE_MAX; ++pass)
    for (size_t i = 0; i < leaves.size(); ++i)
      if (pass == 0 ? leaves[i].top == name : iequals(leaves[i].top, name)) {
        found = i;
        break;
      }
  if (found == SIZE_MAX)
    fail(path_ + ": no column \"" + std::string(name) + "\"");
  const Leaf& lf = leaves[found];
  for (size_t i = 0; i < leaves_.size(); ++i)
    if (leaves_[i] == found)
      return i;
  if (lf.nested) {
    // The top-level schema element of the column.
    const auto& s = meta_->schema;
    size_t pos = 1;
    for (int32_t k = 0; k < s[0].children; ++k) {
      if (s[pos].name == lf.top)
        break;
      pq_tree(s, pos, path_);
    }
    TNode t = pq_tree(s, pos, path_);
    auto spec = std::make_shared<NestSpec>();
    uint32_t nl = 0;
    std::vector<std::pair<int16_t, int16_t>> lv;
    spec->root = pq_node(t, 0, 0, nl, lv, path_);
    Nest n;
    for (uint32_t k = 0; k < nl; ++k) {
      spec->leaf_ids.push_back(found + k);
      pq::Column c = leaf_column(leaves[found + k].el, lf.top);
      c.nested = true;
      c.max_def = lv[k].first;
      c.max_rep = lv[k].second;
      n.leaves.push_back(std::move(c));
    }
    n.spec = std::move(spec);
    n.rl.resize(nl);
    n.rv.resize(nl);
    nests_.push_back(std::move(n));
    pq::Column c;
    c.name = lf.top;
    c.nest = int32_t(nests_.size() - 1);
    cols_.push_back(std::move(c));
    leaves_.push_back(found);
    return cols_.size() - 1;
  }
  cols_.push_back(leaf_column(lf.el, lf.top));
  leaves_.push_back(found);
  return cols_.size() - 1;
}

static pq::Column leaf_column(const SchemaEl& el, const std::string& name) {
  pq::Column c;
  c.name = name;
  c.phys = pq::Phys(el.type);
  c.type_len = el.type_len;
  c.optional = el.rep == 1;
  c.scale = el.scale;
  using pq::Kind;
  using pq::Unit;
  auto unit = [](int u) { return u == 1 ? Unit::Millis : u == 3 ? Unit::Nanos : Unit::Micros; };
  if (el.logical == 6 || el.conv == 6) {
    c.kind = Kind::Date;
  } else if (el.logical == 5 || el.conv == 5) {
    c.kind = Kind::Decimal;
  } else if (el.logical == 8) {
    c.kind = Kind::Timestamp;
    c.unit = unit(el.unit);
  } else if (el.conv == 9 || el.conv == 10) {
    c.kind = Kind::Timestamp;
    c.unit = el.conv == 9 ? Unit::Millis : Unit::Micros;
  } else if (el.logical == 7) {
    c.kind = Kind::Time;
    c.unit = unit(el.unit);
  } else if (el.conv == 7 || el.conv == 8) {
    c.kind = Kind::Time;
    c.unit = el.conv == 7 ? Unit::Millis : Unit::Micros;
  } else if (el.conv == 21) {
    c.kind = Kind::Interval;
  } else if (el.logical == 14) {
    c.kind = Kind::Uuid;
  } else if ((el.logical == 10 && !el.is_signed) || (el.conv >= 11 && el.conv <= 14)) {
    c.kind = Kind::Unsigned;
  }
  if (c.phys == pq::INT96) {
    c.kind = Kind::Timestamp;
    c.unit = Unit::Micros;
  }
  return c;
}

bool ParquetReader::next_group() {
  for (;;) {
    if (next_g_ >= std::min(group_end_, meta_->groups.size())) {
      rows_ = row_ = 0;
      return false;
    }
    group_ = next_g_++;
    rows_ = size_t(meta_->groups[group_].rows);
    if (rows_ == 0)
      continue;
    for (size_t i = 0; i < cols_.size(); ++i)
      if (cols_[i].nest < 0)
        decode(cols_[i], leaves_[i]);
    for (Nest& n : nests_)
      for (size_t k = 0; k < n.leaves.size(); ++k) {
        pq::Column& c = n.leaves[k];
        decode(c, n.spec->leaf_ids[k]);
        // Each row's first level and value.
        auto& rl = n.rl[k];
        auto& rv = n.rv[k];
        rl.clear();
        rv.clear();
        uint32_t v = 0;
        const size_t levels = c.defs.size();
        for (size_t i = 0; i < levels; ++i) {
          if (c.reps.empty() || c.reps[i] == 0) {
            rl.push_back(uint32_t(i));
            rv.push_back(v);
          }
          if (c.max_def == 0 || c.defs[i] == c.max_def)
            ++v;
        }
        if (rl.size() != rows_)
          corrupt(path_, "row count differs in a nested column");
      }
    row_ = 0;
    return true;
  }
}

void ParquetReader::unexpected_null(const char* col) const {
  fail(path_ + ": unexpected NULL in column \"" + col + "\"");
}

void ParquetReader::mismatch(const char* col) const {
  fail(path_ + ": column \"" + col + "\" has an unexpected type");
}

namespace {

// Decodes one column chunk; a function object to keep the state together.
struct ChunkDecoder {
  pq::Column& c;
  const Chunk& m;
  const std::string& path;
  const uint8_t* file;
  size_t file_size;
  size_t rows;
  bool bytes;
  std::vector<int64_t> dnum;
  std::vector<std::string_view> dstr;
  bool have_dict = false;
  std::vector<uint32_t> idx;
  std::vector<int64_t> tmp;

  [[noreturn]] void bad(const char* what) const { corrupt(path, what); }

  char* alloc(size_t n) {
    c.arena.emplace_back(new char[n ? n : 1]);
    return c.arena.back().get();
  }

  // The uncompressed bytes of a page body.
  const uint8_t* inflate(const uint8_t* src, size_t n, size_t un) {
    if (m.codec == 0) {
      if (n != un)
        bad("uncompressed page size mismatch");
      return src;
    }
    uint8_t* d = reinterpret_cast<uint8_t*>(alloc(un));
    bool ok;
    switch (m.codec) {
    case 1:
      ok = snappy(src, n, d, un);
      break;
    case 2:
      ok = gzip(src, n, d, un, path);
      break;
    case 4:
      ok = brotli(src, n, d, un, path);
      break;
    case 5:
      ok = lz4_hadoop(src, n, d, un);
      break;
    case 6:
      ok = zstd(src, n, d, un, path);
      break;
    case 7:
      ok = lz4_block(src, n, d, un) == un;
      break;
    default:
      fail(path + ": unsupported Parquet compression codec " + std::to_string(m.codec));
    }
    if (!ok)
      bad("corrupt compressed page");
    return d;
  }

  size_t width() const {
    switch (c.phys) {
    case pq::INT32:
    case pq::FLOAT:
      return 4;
    case pq::INT64:
    case pq::DOUBLE:
      return 8;
    case pq::INT96:
      return 12;
    case pq::FIXED:
      return size_t(c.type_len);
    default:
      return 0;
    }
  }

  // A fixed-width stored value as an int64 slot.
  int64_t fixed_num(const uint8_t* p) const {
    switch (c.phys) {
    case pq::INT32: {
      int32_t v;
      std::memcpy(&v, p, 4);
      return c.kind == pq::Kind::Unsigned ? int64_t(uint32_t(v)) : int64_t(v);
    }
    case pq::FLOAT: {
      float f;
      std::memcpy(&f, p, 4);
      return std::bit_cast<int64_t>(double(f));
    }
    case pq::INT96: {
      int64_t nanos;
      int32_t jd;
      std::memcpy(&nanos, p, 8);
      std::memcpy(&jd, p + 8, 4);
      return (int64_t(jd) - 2440588) * MICROS_PER_DAY + nanos / 1000;
    }
    default: {
      int64_t v;
      std::memcpy(&v, p, 8);
      return v;
    }
    }
  }

  // PLAIN values: nn of them into num/str; returns the end.
  const uint8_t* plain(const uint8_t* p, const uint8_t* e, size_t nn, int64_t* num,
                       std::string_view* str) {
    if (c.phys == pq::BOOLEAN) {
      if (size_t(e - p) < (nn + 7) / 8)
        bad("truncated BOOLEAN page");
      for (size_t i = 0; i < nn; ++i)
        num[i] = (p[i >> 3] >> (i & 7)) & 1;
      return p + (nn + 7) / 8;
    }
    if (c.phys == pq::BYTE_ARRAY) {
      for (size_t i = 0; i < nn; ++i) {
        if (e - p < 4)
          bad("truncated BYTE_ARRAY page");
        uint32_t len;
        std::memcpy(&len, p, 4);
        p += 4;
        if (len > size_t(e - p))
          bad("truncated BYTE_ARRAY value");
        str[i] = std::string_view(reinterpret_cast<const char*>(p), len);
        p += len;
      }
      return p;
    }
    size_t w = width();
    if (w == 0 || size_t(e - p) / w < nn)
      bad("truncated page");
    if (c.phys == pq::FIXED) {
      for (size_t i = 0; i < nn; ++i)
        str[i] = std::string_view(reinterpret_cast<const char*>(p + i * w), w);
    } else if (c.phys == pq::INT64 || c.phys == pq::DOUBLE) {
      std::memcpy(num, p, nn * 8);
    } else {
      for (size_t i = 0; i < nn; ++i)
        num[i] = fixed_num(p + i * w);
    }
    return p + nn * w;
  }

  void dictionary(const uint8_t* p, const uint8_t* e, size_t n) {
    if (bytes) {
      dstr.resize(n);
      plain(p, e, n, nullptr, dstr.data());
    } else {
      dnum.resize(n);
      plain(p, e, n, dnum.data(), nullptr);
    }
    have_dict = true;
  }

  // The nn non-NULL values of a data page.
  void values(int enc, const uint8_t* p, const uint8_t* e, size_t nn, int64_t* num,
              std::string_view* str) {
    switch (enc) {
    case 0: // PLAIN
      plain(p, e, nn, num, str);
      return;
    case 2: // PLAIN_DICTIONARY
    case 8: { // RLE_DICTIONARY
      if (!have_dict)
        bad("dictionary page missing");
      if (nn == 0)
        return;
      if (p >= e)
        bad("truncated dictionary indices");
      int w = *p++;
      idx.resize(nn);
      rle_hybrid(p, e, w, nn, idx.data(), path);
      size_t dn = bytes ? dstr.size() : dnum.size();
      for (size_t i = 0; i < nn; ++i)
        if (idx[i] >= dn)
          bad("dictionary index out of range");
      if (bytes)
        for (size_t i = 0; i < nn; ++i)
          str[i] = dstr[idx[i]];
      else
        for (size_t i = 0; i < nn; ++i)
          num[i] = dnum[idx[i]];
      return;
    }
    case 3: { // RLE (booleans)
      if (c.phys != pq::BOOLEAN)
        break;
      if (e - p < 4)
        bad("truncated RLE booleans");
      uint32_t len;
      std::memcpy(&len, p, 4);
      p += 4;
      if (len > size_t(e - p))
        bad("truncated RLE booleans");
      rle_hybrid(p, p + len, 1, nn, num, path);
      return;
    }
    case 5: { // DELTA_BINARY_PACKED
      if (c.phys != pq::INT32 && c.phys != pq::INT64)
        break;
      delta_bp(p, e, nn, num, path);
      if (c.phys == pq::INT32)
        for (size_t i = 0; i < nn; ++i)
          num[i] = c.kind == pq::Kind::Unsigned ? int64_t(uint32_t(num[i])) : int64_t(int32_t(num[i]));
      return;
    }
    case 6: { // DELTA_LENGTH_BYTE_ARRAY
      if (!bytes)
        break;
      tmp.resize(nn);
      p = delta_bp(p, e, nn, tmp.data(), path);
      for (size_t i = 0; i < nn; ++i) {
        uint64_t len = uint64_t(tmp[i]);
        if (len > uint64_t(e - p))
          bad("truncated DELTA_LENGTH_BYTE_ARRAY value");
        str[i] = std::string_view(reinterpret_cast<const char*>(p), len);
        p += len;
      }
      return;
    }
    case 7: { // DELTA_BYTE_ARRAY
      if (!bytes)
        break;
      std::vector<int64_t> prefix(nn);
      p = delta_bp(p, e, nn, prefix.data(), path);
      tmp.resize(nn);
      p = delta_bp(p, e, nn, tmp.data(), path);
      uint64_t total = 0;
      const uint8_t* q = p;
      for (size_t i = 0; i < nn; ++i) {
        if (uint64_t(tmp[i]) > uint64_t(e - q) || uint64_t(prefix[i]) > (1ull << 31))
          bad("truncated DELTA_BYTE_ARRAY value");
        q += tmp[i];
        total += uint64_t(prefix[i]) + uint64_t(tmp[i]);
      }
      char* out = alloc(total);
      std::string_view prev;
      for (size_t i = 0; i < nn; ++i) {
        size_t pre = size_t(prefix[i]), suf = size_t(tmp[i]);
        if (pre > prev.size())
          bad("DELTA_BYTE_ARRAY prefix too long");
        std::memcpy(out, prev.data(), pre);
        std::memcpy(out + pre, p, suf);
        p += suf;
        str[i] = prev = std::string_view(out, pre + suf);
        out += pre + suf;
      }
      return;
    }
    case 9: { // BYTE_STREAM_SPLIT
      size_t w = width();
      if (w == 0 || c.phys == pq::INT96 || size_t(e - p) / w < nn)
        break;
      char* out = alloc(nn * w);
      for (size_t i = 0; i < nn; ++i)
        for (size_t k = 0; k < w; ++k)
          out[i * w + k] = char(p[k * nn + i]);
      plain(reinterpret_cast<const uint8_t*>(out), reinterpret_cast<const uint8_t*>(out) + nn * w,
            nn, num, str);
      return;
    }
    default:
      break;
    }
    fail(path + ": unsupported Parquet encoding " + std::to_string(enc) + " in column \"" + c.name +
         "\"");
  }

  static int level_width(int max) {
    int w = 0;
    while ((1 << w) <= max)
      ++w;
    return w;
  }

  // A leaf of a nested column: levels for every entry, values only for
  // the non-NULL ones (dense).
  void run_nested() {
    c.raw = nullptr;
    if (m.num_values < 0 || size_t(m.num_values) > (size_t(1) << 31))
      bad("bad value count");
    const size_t total = size_t(m.num_values);
    c.defs.assign(total, 0);
    c.reps.assign(total, 0);
    if (bytes)
      c.str.resize(total);
    else
      c.num.resize(total);
    int64_t start = m.dict_off > 0 && m.dict_off < m.data_off ? m.dict_off : m.data_off;
    if (start < 4 || size_t(start) >= file_size)
      bad("bad column chunk offset");
    const uint8_t* p = file + start;
    const uint8_t* end = file + file_size;
    const int dw = level_width(c.max_def), rw = level_width(c.max_rep);
    size_t pos = 0, vpos = 0;
    while (pos < total) {
      TIn in{p, end, &path};
      PageHeader h = parse_page_header(in);
      p = in.p;
      if (h.csize < 0 || h.usize < 0 || size_t(h.csize) > size_t(end - p))
        bad("bad page size");
      const uint8_t* body = p;
      p += h.csize;
      if (h.type == 2) {
        const uint8_t* d = inflate(body, size_t(h.csize), size_t(h.usize));
        dictionary(d, d + h.usize, size_t(std::max(0, h.num_values)));
        continue;
      }
      if (h.type != 0 && h.type != 3)
        continue;
      size_t n = size_t(std::max(0, h.num_values));
      if (n > total - pos)
        bad("more values than the column chunk has");
      const uint8_t* v;
      const uint8_t* ve;
      if (h.type == 0) {
        v = inflate(body, size_t(h.csize), size_t(h.usize));
        ve = v + h.usize;
        auto levels = [&](int w, uint8_t* out) {
          if (ve - v < 4)
            bad("truncated levels");
          uint32_t len;
          std::memcpy(&len, v, 4);
          if (len > size_t(ve - v - 4))
            bad("truncated levels");
          rle_hybrid(v + 4, v + 4 + len, w, n, out, path);
          v += 4 + len;
        };
        if (c.max_rep > 0)
          levels(rw, c.reps.data() + pos);
        if (c.max_def > 0)
          levels(dw, c.defs.data() + pos);
      } else {
        size_t lv = size_t(h.def_len) + size_t(h.rep_len);
        if (h.def_len < 0 || h.rep_len < 0 || lv > size_t(h.csize) || lv > size_t(h.usize))
          bad("bad level sizes");
        if (c.max_rep > 0)
          rle_hybrid(body, body + h.rep_len, rw, n, c.reps.data() + pos, path);
        if (c.max_def > 0)
          rle_hybrid(body + h.rep_len, body + lv, dw, n, c.defs.data() + pos, path);
        if (h.compressed && m.codec != 0) {
          v = inflate(body + lv, size_t(h.csize) - lv, size_t(h.usize) - lv);
        } else {
          v = body + lv;
          if (h.csize != h.usize)
            bad("uncompressed page size mismatch");
        }
        ve = v + (size_t(h.usize) - lv);
      }
      size_t nn = 0;
      for (size_t i = pos; i < pos + n; ++i)
        nn += c.defs[i] == c.max_def;
      if (bytes)
        values(h.encoding, v, ve, nn, nullptr, c.str.data() + vpos);
      else
        values(h.encoding, v, ve, nn, c.num.data() + vpos, nullptr);
      vpos += nn;
      pos += n;
    }
  }

  void run() {
    if (c.nested)
      return run_nested();
    c.raw = nullptr;
    // A flat column has one value per row.
    if (m.num_values < 0 || size_t(m.num_values) != rows || rows > (size_t(1) << 31))
      bad("row count differs from the column's value count");
    if (bytes)
      c.str.resize(rows);
    else
      c.num.resize(rows);
    if (c.optional)
      c.valid.resize(rows);
    int64_t start = m.dict_off > 0 && m.dict_off < m.data_off ? m.dict_off : m.data_off;
    if (start < 4 || size_t(start) >= file_size)
      bad("bad column chunk offset");
    const uint8_t* p = file + start;
    const uint8_t* end = file + file_size;
    size_t pos = 0;
    while (pos < rows) {
      TIn in{p, end, &path};
      PageHeader h = parse_page_header(in);
      p = in.p;
      if (h.csize < 0 || h.usize < 0 || size_t(h.csize) > size_t(end - p))
        bad("bad page size");
      const uint8_t* body = p;
      p += h.csize;
      if (h.type == 2) { // dictionary
        const uint8_t* d = inflate(body, size_t(h.csize), size_t(h.usize));
        dictionary(d, d + h.usize, size_t(std::max(0, h.num_values)));
        continue;
      }
      if (h.type != 0 && h.type != 3)
        continue; // index pages and the like
      size_t n = size_t(std::max(0, h.num_values));
      if (n > rows - pos)
        bad("more values than rows");
      const uint8_t* v;
      const uint8_t* ve;
      const uint8_t* levels;
      size_t levels_len = 0;
      if (h.type == 0) {
        v = inflate(body, size_t(h.csize), size_t(h.usize));
        ve = v + h.usize;
        if (c.optional) {
          if (ve - v < 4)
            bad("truncated definition levels");
          uint32_t len;
          std::memcpy(&len, v, 4);
          if (len > size_t(ve - v - 4))
            bad("truncated definition levels");
          levels = v + 4;
          levels_len = len;
          v += 4 + len;
        } else {
          levels = v;
        }
      } else {
        size_t lv = size_t(h.def_len) + size_t(h.rep_len);
        if (h.def_len < 0 || h.rep_len < 0 || lv > size_t(h.csize) || lv > size_t(h.usize))
          bad("bad level sizes");
        levels = body + h.rep_len;
        levels_len = size_t(h.def_len);
        if (h.compressed && m.codec != 0) {
          v = inflate(body + lv, size_t(h.csize) - lv, size_t(h.usize) - lv);
        } else {
          v = body + lv;
          if (h.csize != h.usize)
            bad("uncompressed page size mismatch");
        }
        ve = v + (size_t(h.usize) - lv);
      }
      size_t nn = n;
      if (c.optional) {
        uint8_t* valid = c.valid.data() + pos;
        rle_hybrid(levels, levels + levels_len, 1, n, valid, path);
        nn = 0;
        for (size_t i = 0; i < n; ++i)
          nn += valid[i];
      }
      // The whole chunk in one plain page without NULLs (as castql writes
      // it): read in place.
      size_t w = c.phys == pq::INT32 ? 4 : (c.phys == pq::INT64 || c.phys == pq::DOUBLE) ? 8 : 0;
      if (pos == 0 && n == rows && nn == n && w && h.encoding == 0 && size_t(ve - v) / w >= n) {
        c.raw = reinterpret_cast<const char*>(v);
        c.raw_w = uint8_t(w);
        pos += n;
        continue;
      }
      if (bytes) {
        values(h.encoding, v, ve, nn, nullptr, c.str.data() + pos);
        if (nn < n)
          scatter(c.str.data() + pos, c.valid.data() + pos, n, nn, std::string_view());
      } else {
        values(h.encoding, v, ve, nn, c.num.data() + pos, nullptr);
        if (nn < n)
          scatter(c.num.data() + pos, c.valid.data() + pos, n, nn, int64_t(0));
      }
      pos += n;
    }
  }
};

} // namespace

void ParquetReader::decode(pq::Column& c, size_t leaf) {
  const Group& g = meta_->groups[group_];
  c.arena.clear();
  ChunkDecoder d{c,     g.cols[leaf], path_,
                 data_, size_,        rows_,
                 c.phys == pq::BYTE_ARRAY || c.phys == pq::FIXED};
  d.run();
}

// ------------------------------------------------------------------ writer

namespace {
// Row groups are the unit of parallel reading: small enough to balance
// threads, large enough to keep per-group overhead negligible.
constexpr size_t GROUP_ROWS = size_t(1) << 17;
constexpr size_t GROUP_BYTES = size_t(1) << 28;
} // namespace

ParquetWriter::ParquetWriter(const char* path, std::vector<OutCol> cols) : path_(path) {
  f_ = std::fopen(path, "wb");
  if (!f_)
    fail(std::string("cannot write ") + path);
  init(cols);
  write("PAR1");
}

ParquetWriter::ParquetWriter(std::vector<OutCol> cols) : path_("<memory>"), memory_(true) {
  init(cols);
}

namespace {
pq::Phys out_phys(OutKind k, int width) {
  switch (k) {
  case OutKind::I64:
  case OutKind::U64:
  case OutKind::Timestamp:
  case OutKind::TimestampTz:
  case OutKind::Time:
  case OutKind::TimeTz:
    return pq::INT64;
  case OutKind::I128:
  case OutKind::Interval:
    return pq::FIXED;
  case OutKind::Float:
    return pq::DOUBLE;
  case OutKind::Text:
  case OutKind::Blob:
    return pq::BYTE_ARRAY;
  case OutKind::Bool:
    return pq::BOOLEAN;
  case OutKind::Decimal:
    return width <= 9 ? pq::INT32 : width <= 18 ? pq::INT64 : pq::FIXED;
  default:
    return pq::INT32;
  }
}
} // namespace

void ParquetWriter::init(const std::vector<OutCol>& cols) {
  outs_ = cols;
  for (const OutCol& s : cols) {
    first_.push_back(cols_.size());
    if (s.kind != OutKind::Nested) {
      Buf b;
      b.spec = s;
      b.phys = out_phys(s.kind, s.width);
      cols_.push_back(std::move(b));
      continue;
    }
    // The leaves, with their levels and paths.
    size_t i = 0;
    std::vector<std::string> path;
    auto walk = [&](auto&& self, int def, int rep) -> void {
      if (i >= s.nested.size())
        fail(path_ + ": internal error: bad nested type of column \"" + s.name + "\"");
      const PqNode& n = s.nested[i++];
      if (n.opt)
        ++def;
      path.push_back(n.name);
      switch (n.kind) {
      case PqNode::Leaf: {
        Buf b;
        b.spec = OutCol{s.name, n.leaf, n.width, n.scale, false};
        b.phys = out_phys(n.leaf, n.width);
        b.nested = true;
        b.max_def = int16_t(def);
        b.max_rep = int16_t(rep);
        b.path = path;
        cols_.push_back(std::move(b));
        break;
      }
      case PqNode::List:
        path.push_back("list");
        self(self, def + 1, rep + 1);
        path.pop_back();
        break;
      case PqNode::Map:
        path.push_back("key_value");
        self(self, def + 1, rep + 1);
        self(self, def + 1, rep + 1);
        path.pop_back();
        break;
      case PqNode::Struct:
        for (uint32_t k = 0; k < n.children; ++k)
          self(self, def, rep);
        break;
      }
      path.pop_back();
    };
    walk(walk, 0, 0);
    if (std::any_of(cols_.begin() + ptrdiff_t(first_.back()), cols_.end(),
                    [](const Buf& b) { return b.max_def > 255; }))
      fail(path_ + ": column \"" + s.name + "\" is nested too deeply for Parquet output");
  }
  first_.push_back(cols_.size());
}

void ParquetWriter::write(std::string_view s) {
  if (std::fwrite(s.data(), 1, s.size(), f_) != s.size())
    fail("cannot write " + path_);
  offset_ += s.size();
}

// Appends the rows buffered by `p` (which never flushes) as if they had been
// written here: in blocks up to the next 4096-row checkpoint of end(), so
// row groups end where they would have when writing on one thread.
void ParquetWriter::absorb(ParquetWriter& p) {
  struct Cursor {
    size_t row = 0, byte = 0, bit = 0;
  };
  std::vector<Cursor> cur(cols_.size());
  for (size_t done = 0; done < p.rows_;) {
    size_t n = std::min(4096 - rows_ % 4096, p.rows_ - done);
    for (size_t i = 0; i < cols_.size(); ++i) {
      Buf& d = cols_[i];
      const Buf& s = p.cols_[i];
      Cursor& c = cur[i];
      size_t vals = n;
      if (s.nested) {
        // Rows to level entries.
        const size_t e0 = s.row_starts[c.row];
        const size_t e1 = c.row + n < s.row_starts.size() ? s.row_starts[c.row + n] : s.defs.size();
        for (size_t r = c.row; r < c.row + n; ++r)
          d.row_starts.push_back(uint32_t(d.defs.size() + (s.row_starts[r] - e0)));
        vals = 0;
        for (size_t e = e0; e < e1; ++e)
          vals += s.defs[e] == s.max_def;
        d.defs.insert(d.defs.end(), s.defs.begin() + ptrdiff_t(e0), s.defs.begin() + ptrdiff_t(e1));
        d.reps.insert(d.reps.end(), s.reps.begin() + ptrdiff_t(e0), s.reps.begin() + ptrdiff_t(e1));
        d.nulls += (e1 - e0) - vals;
      } else if (s.spec.nullable) {
        vals = 0;
        for (size_t r = c.row; r < c.row + n; ++r)
          vals += s.defs[r];
        d.defs.insert(d.defs.end(), s.defs.begin() + ptrdiff_t(c.row), s.defs.begin() + ptrdiff_t(c.row + n));
        d.nulls += n - vals;
      }
      c.row += n;
      if (d.phys == pq::BOOLEAN) {
        for (size_t v = 0; v < vals; ++v, ++c.bit)
          d.put_bool(s.data[c.bit / 8] >> (c.bit % 8) & 1);
        continue;
      }
      size_t len = 0;
      switch (d.phys) {
      case pq::INT32: len = vals * 4; break;
      case pq::INT64:
      case pq::DOUBLE: len = vals * 8; break;
      case pq::FIXED: len = vals * 16; break;
      default: // BYTE_ARRAY: 4-byte length, then the bytes
        for (size_t v = 0; v < vals; ++v) {
          uint32_t l;
          std::memcpy(&l, s.data.data() + c.byte + len, 4);
          len += 4 + l;
        }
      }
      d.data.append(s.data, c.byte, len);
      c.byte += len;
    }
    done += n;
    rows_ += n;
    if (rows_ % 4096 == 0)
      check_group();
  }
  p.cols_.clear();
  p.rows_ = 0;
}

void ParquetWriter::null() {
  const size_t c = ci_++;
  if (!outs_[c].nullable)
    fail(path_ + ": NULL in NOT NULL column \"" + outs_[c].name + "\"");
  for (size_t k = first_[c]; k < first_[c + 1]; ++k) {
    Buf& b = cols_[k];
    if (b.nested) {
      b.row_starts.push_back(uint32_t(b.defs.size()));
      b.reps.push_back(0);
    }
    b.defs.push_back(0);
    ++b.nulls;
  }
}

void ParquetWriter::end() {
  if (ci_ != outs_.size())
    fail(path_ + ": internal error: wrong number of fields in a row");
  ci_ = 0;
  ++rows_;
  if (rows_ % 4096 == 0 && !memory_)
    check_group();
}

void ParquetWriter::check_group() {
  size_t bytes = 0;
  for (const Buf& b : cols_)
    bytes += b.data.size();
  if (rows_ >= GROUP_ROWS || bytes >= GROUP_BYTES)
    flush_group();
}

void ParquetWriter::flush_group() {
  if (rows_ == 0)
    return;
  GroupInfo gi;
  gi.rows = rows_;
  for (Buf& b : cols_) {
    std::string page;
    size_t values = rows_;
    if (b.nested) {
      // Repetition, then definition levels: RLE/bit-packed hybrid,
      // bit-packed throughout.
      values = b.defs.size();
      auto levels = [&](const std::vector<uint8_t>& lv, int max) {
        int w = 0;
        while ((1 << w) <= max)
          ++w;
        TOut o;
        size_t groups = (lv.size() + 7) / 8;
        o.varint((uint64_t(groups) << 1) | 1);
        std::string bits(groups * size_t(w), '\0');
        size_t bit = 0;
        for (size_t i = 0; i < groups * 8; ++i) {
          unsigned v = i < lv.size() ? lv[i] : 0;
          for (int k = 0; k < w; ++k, ++bit)
            if (v >> k & 1)
              bits[bit >> 3] |= char(1 << (bit & 7));
        }
        o.s += bits;
        uint32_t len = uint32_t(o.s.size());
        page.append(reinterpret_cast<const char*>(&len), 4);
        page += o.s;
      };
      if (b.max_rep > 0)
        levels(b.reps, b.max_rep);
      if (b.max_def > 0)
        levels(b.defs, b.max_def);
    } else if (b.spec.nullable) {
      // Definition levels: one RLE run when there are no NULLs, otherwise
      // bit-packed.
      TOut lv;
      if (b.nulls == 0) {
        lv.varint(uint64_t(rows_) << 1);
        lv.s.push_back(1);
      } else {
        size_t groups = (rows_ + 7) / 8;
        lv.varint((uint64_t(groups) << 1) | 1);
        std::string bits(groups, '\0');
        for (size_t i = 0; i < rows_; ++i)
          bits[i >> 3] |= char(b.defs[i] << (i & 7));
        lv.s += bits;
      }
      uint32_t len = uint32_t(lv.s.size());
      page.append(reinterpret_cast<const char*>(&len), 4);
      page += lv.s;
    }
    page += b.data;
    TOut h;
    h.begin();
    h.i32(1, 0); // DATA_PAGE
    h.i32(2, int64_t(page.size()));
    h.i32(3, int64_t(page.size()));
    h.begin(5);
    h.i32(1, int64_t(values));
    h.i32(2, 0); // PLAIN
    h.i32(3, 3); // RLE
    h.i32(4, 3);
    h.end();
    h.end();
    size_t page_off = offset_;
    size_t chunk_bytes = h.s.size() + page.size();
    if (page.size() > size_t(INT32_MAX))
      fail(path_ + ": column chunk too large");
    write(h.s);
    write(page);
    gi.bytes += chunk_bytes;
    gi.cols.push_back(ChunkInfo{page_off, chunk_bytes, b.nulls, values});
    b.data.clear();
    b.defs.clear();
    b.reps.clear();
    b.row_starts.clear();
    b.nulls = 0;
    b.bits = 0;
  }
  groups_.push_back(std::move(gi));
  total_rows_ += rows_;
  rows_ = 0;
}

void ParquetWriter::close() {
  if (memory_)
    return;
  if (!f_)
    return;
  flush_group();
  TOut m;
  m.begin();
  m.i32(1, 1);
  size_t elements = 1;
  for (const OutCol& s : outs_) {
    if (s.kind != OutKind::Nested) {
      ++elements;
      continue;
    }
    for (const PqNode& n : s.nested)
      elements += n.kind == PqNode::List || n.kind == PqNode::Map ? 2 : 1;
  }
  m.list(2, 12, elements);
  m.begin();
  m.str(4, "schema");
  m.i32(5, int64_t(outs_.size()));
  m.end();
  std::string intervals;
  // A leaf element: `s` gives its type, `phys` how it is stored.
  auto leaf_el = [&](const OutCol& s, pq::Phys phys, int rep, const char* name) {
    m.begin();
    m.i32(1, phys);
    if (phys == pq::FIXED)
      m.i32(2, 16);
    m.i32(3, rep);
    m.str(4, name);
    // ConvertedType, then LogicalType.
    auto integer = [&](int conv, int bits, bool sign) {
      m.i32(6, conv);
      m.begin(10);
      m.begin(10);
      m.fh(1, 3);
      m.s.push_back(char(bits));
      m.boolean(2, sign);
      m.end();
      m.end();
    };
    auto temporal = [&](int conv, int16_t lt, bool utc = false) {
      m.i32(6, conv);
      m.begin(10);
      m.begin(lt);
      m.boolean(1, utc);
      m.begin(2);
      m.begin(2); // MICROS
      m.end();
      m.end();
      m.end();
      m.end();
    };
    auto decimal = [&](int precision, int scale) {
      m.i32(6, 5);
      m.i32(7, scale);
      m.i32(8, precision);
      m.begin(10);
      m.begin(5);
      m.i32(1, scale);
      m.i32(2, precision);
      m.end();
      m.end();
    };
    switch (s.kind) {
    case OutKind::I8:
      integer(15, 8, true);
      break;
    case OutKind::I16:
      integer(16, 16, true);
      break;
    case OutKind::I32:
      integer(17, 32, true);
      break;
    case OutKind::I64:
      integer(18, 64, true);
      break;
    case OutKind::U8:
      integer(11, 8, false);
      break;
    case OutKind::U16:
      integer(12, 16, false);
      break;
    case OutKind::U32:
      integer(13, 32, false);
      break;
    case OutKind::U64:
      integer(14, 64, false);
      break;
    case OutKind::I128:
      decimal(38, 0);
      break;
    case OutKind::Decimal:
      decimal(s.width, s.scale);
      break;
    case OutKind::Text:
      m.i32(6, 0);
      m.begin(10);
      m.begin(1);
      m.end();
      m.end();
      break;
    case OutKind::Date:
      m.i32(6, 6);
      m.begin(10);
      m.begin(6);
      m.end();
      m.end();
      break;
    case OutKind::Timestamp:
      temporal(10, 8);
      break;
    case OutKind::TimestampTz:
      temporal(10, 8, true);
      break;
    case OutKind::Time:
      temporal(8, 7);
      break;
    case OutKind::TimeTz:
      temporal(8, 7, true);
      break;
    case OutKind::Interval:
      // (months, days, microseconds): lossless, unlike Parquet's INTERVAL
      // (milliseconds). Marked in the key-value metadata.
      intervals += intervals.empty() ? "" : "\n";
      intervals += s.name;
      break;
    default:
      break;
    }
    m.end();
  };
  auto group = [&](int rep, const char* name, uint32_t children, int conv, int16_t logical) {
    m.begin();
    m.i32(3, rep);
    m.str(4, name);
    m.i32(5, children);
    if (conv >= 0) {
      m.i32(6, conv);
      m.begin(10);
      m.begin(logical);
      m.end();
      m.end();
    }
    m.end();
  };
  size_t leaf = 0;
  for (const OutCol& s : outs_) {
    if (s.kind != OutKind::Nested) {
      leaf_el(s, cols_[leaf++].phys, s.nullable ? 1 : 0, s.name);
      continue;
    }
    size_t i = 0;
    auto walk = [&](auto&& self) -> void {
      const PqNode& n = s.nested[i++];
      const int rep = n.opt ? 1 : 0;
      switch (n.kind) {
      case PqNode::Leaf: {
        const Buf& b = cols_[leaf++];
        // An INTERVAL is recorded in the metadata by its dotted path.
        std::string p;
        for (const std::string& part : b.path)
          p += (p.empty() ? "" : ".") + part;
        leaf_el(OutCol{p.c_str(), n.leaf, n.width, n.scale, n.opt}, b.phys, rep, n.name);
        break;
      }
      case PqNode::List:
        group(rep, n.name, 1, 3, 3); // LIST
        group(2, "list", 1, -1, 0);
        self(self);
        break;
      case PqNode::Map:
        group(rep, n.name, 1, 1, 2); // MAP
        group(2, "key_value", 2, -1, 0);
        self(self);
        self(self);
        break;
      case PqNode::Struct:
        group(rep, n.name, n.children, -1, 0);
        for (uint32_t k = 0; k < n.children; ++k)
          self(self);
        break;
      }
    };
    walk(walk);
  }
  m.i64(3, int64_t(total_rows_));
  m.list(4, 12, groups_.size());
  for (const GroupInfo& gi : groups_) {
    m.begin(); // RowGroup
    m.list(1, 12, cols_.size());
    for (size_t i = 0; i < cols_.size(); ++i) {
      const Buf& b = cols_[i];
      const ChunkInfo& c = gi.cols[i];
      m.begin(); // ColumnChunk
      m.i64(2, int64_t(c.off));
      m.begin(3);
      m.i32(1, b.phys);
      m.list(2, 5, 2);
      m.zz(0); // PLAIN
      m.zz(3); // RLE
      if (b.nested) {
        m.list(3, 8, b.path.size());
        for (const std::string& p : b.path) {
          m.varint(p.size());
          m.s.append(p);
        }
      } else {
        m.list(3, 8, 1);
        m.varint(std::strlen(b.spec.name));
        m.s.append(b.spec.name);
      }
      m.i32(4, 0); // UNCOMPRESSED
      m.i64(5, int64_t(c.values));
      m.i64(6, int64_t(c.bytes));
      m.i64(7, int64_t(c.bytes));
      m.i64(9, int64_t(c.off));
      m.begin(12); // Statistics
      m.i64(3, int64_t(c.nulls));
      m.end();
      m.end();
      m.end();
    }
    m.i64(2, int64_t(gi.bytes));
    m.i64(3, int64_t(gi.rows));
    m.end();
  }
  if (!intervals.empty()) {
    m.list(5, 12, 1);
    m.begin();
    m.str(1, "castql:interval_columns");
    m.str(2, intervals);
    m.end();
  }
  m.str(6, "castql");
  m.end();
  write(m.s);
  uint32_t len = uint32_t(m.s.size());
  write(std::string(reinterpret_cast<const char*>(&len), 4) + "PAR1");
  if (std::fclose(f_) != 0)
    fail("cannot write " + path_);
  f_ = nullptr;
}

// ------------------------------------------------------------------ Writer

Writer::Writer(std::vector<OutCol> cols, bool parquet) {
  if (parquet)
    pq_ = std::make_unique<ParquetWriter>(std::move(cols));
  else
    csv_ = std::make_unique<CsvWriter>();
}

Writer& Writer::part(size_t t) {
  if (t == 0 && (direct_ || parts_.size() == 1))
    return *this;
  auto& p = parts_[t];
  if (!p)
    p.reset(new Writer(cols_, pq_ != nullptr));
  return *p;
}

void Writer::close() {
  for (auto& p : parts_) {
    if (!p)
      continue;
    if (pq_)
      pq_->absorb(*p->pq_);
    else
      csv_->absorb(*p->csv_);
    p.reset();
  }
  if (pq_)
    pq_->close();
  else
    csv_->close();
}

Writer::Writer(const char* path, std::vector<OutCol> cols)
    : cols_(cols), direct_(path != nullptr), parts_(threads()) {
  std::string_view p = path ? path : "";
  auto ends = [&](std::string_view s) {
    return p.size() >= s.size() && iequals(p.substr(p.size() - s.size()), s);
  };
  // The driver writes to `<name>.parquet.tmp` and renames it.
  if (ends(".parquet") || ends(".parquet.tmp")) {
    pq_ = std::make_unique<ParquetWriter>(path, std::move(cols));
  } else {
    csv_ = std::make_unique<CsvWriter>(path);
    for (const OutCol& c : cols)
      csv_->field(std::string_view(c.name));
    csv_->end();
  }
}

} // namespace castql
