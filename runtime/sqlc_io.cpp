// Parquet reading and writing for sqlc models.
//
// Reading supports flat (non-nested) columns of every physical type, data
// pages v1 and v2, dictionaries, the PLAIN, RLE, DELTA_BINARY_PACKED,
// DELTA_LENGTH_BYTE_ARRAY, DELTA_BYTE_ARRAY and BYTE_STREAM_SPLIT encodings,
// and the SNAPPY, LZ4_RAW and (hadoop) LZ4 codecs; GZIP, ZSTD and BROTLI use
// the system's zlib, libzstd and libbrotlidec, loaded when first needed.
//
// Writing produces PLAIN, uncompressed pages: the output of one model is
// read by the next one, and decoding plain values is the fastest.

#include "sqlc_runtime.hpp"
#include <dlfcn.h>
#include <fcntl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

namespace sqlc {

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

bool gzip(const uint8_t* s, size_t n, uint8_t* d, size_t un, const std::string& path) {
  using Init = int (*)(ZStream*, int, const char*, int);
  using Inflate = int (*)(ZStream*, int);
  static void* lib = load_lib({"libz.so.1", "libz.so", "libz.1.dylib", "libz.dylib"});
  if (!lib)
    fail(path + ": reading GZIP-compressed Parquet needs zlib, which was not found");
  static auto init = reinterpret_cast<Init>(::dlsym(lib, "inflateInit2_"));
  static auto inflate = reinterpret_cast<Inflate>(::dlsym(lib, "inflate"));
  static auto finish = reinterpret_cast<int (*)(ZStream*)>(::dlsym(lib, "inflateEnd"));
  if (!init || !inflate || !finish)
    fail(path + ": zlib lacks inflate");
  ZStream z{};
  // 15 + 32: a zlib or gzip header, detected automatically.
  if (init(&z, 15 + 32, "1.2.13", int(sizeof(ZStream))) != 0)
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
}

ParquetReader::ParquetReader(ParquetReader& base, size_t part)
    : path_(base.path_), data_(base.data_), size_(base.size_), meta_(base.meta_),
      leaves_(base.leaves_) {
  for (const pq::Column& b : base.cols_) {
    pq::Column c;
    c.name = b.name;
    c.phys = b.phys;
    c.kind = b.kind;
    c.unit = b.unit;
    c.type_len = b.type_len;
    c.scale = b.scale;
    c.optional = b.optional;
    cols_.push_back(std::move(c));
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
  if (lf.nested)
    fail(path_ + ": column \"" + lf.top + "\" is nested (LIST, STRUCT or MAP), which is not supported yet");
  for (size_t i = 0; i < leaves_.size(); ++i)
    if (leaves_[i] == found)
      return i;
  const SchemaEl& el = lf.el;
  pq::Column c;
  c.name = lf.top;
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
  cols_.push_back(std::move(c));
  leaves_.push_back(found);
  return cols_.size() - 1;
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
      decode(cols_[i], leaves_[i]);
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

  void run() {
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
      // The whole chunk in one plain page without NULLs (as sqlc writes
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

void ParquetWriter::init(const std::vector<OutCol>& cols) {
  for (const OutCol& s : cols) {
    Buf b;
    b.spec = s;
    switch (s.kind) {
    case OutKind::I64:
    case OutKind::U64:
    case OutKind::Timestamp:
    case OutKind::TimestampTz:
    case OutKind::Time:
      b.phys = pq::INT64;
      break;
    case OutKind::I128:
    case OutKind::Interval:
      b.phys = pq::FIXED;
      break;
    case OutKind::Float:
      b.phys = pq::DOUBLE;
      break;
    case OutKind::Text:
      b.phys = pq::BYTE_ARRAY;
      break;
    case OutKind::Bool:
      b.phys = pq::BOOLEAN;
      break;
    case OutKind::Decimal:
      b.phys = s.width <= 9 ? pq::INT32 : s.width <= 18 ? pq::INT64 : pq::FIXED;
      break;
    default:
      b.phys = pq::INT32;
      break;
    }
    cols_.push_back(std::move(b));
  }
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
      if (s.spec.nullable) {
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
  Buf& b = cols_[ci_++];
  if (!b.spec.nullable)
    fail(path_ + ": NULL in NOT NULL column \"" + b.spec.name + "\"");
  b.defs.push_back(0);
  ++b.nulls;
}

void ParquetWriter::end() {
  if (ci_ != cols_.size())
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
    if (b.spec.nullable) {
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
    h.i32(1, int64_t(rows_));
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
    gi.cols.push_back(ChunkInfo{page_off, chunk_bytes, b.nulls});
    b.data.clear();
    b.defs.clear();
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
  m.list(2, 12, cols_.size() + 1);
  m.begin();
  m.str(4, "schema");
  m.i32(5, int64_t(cols_.size()));
  m.end();
  std::string intervals;
  for (const Buf& b : cols_) {
    const OutCol& s = b.spec;
    m.begin();
    m.i32(1, b.phys);
    if (b.phys == pq::FIXED)
      m.i32(2, 16);
    m.i32(3, s.nullable ? 1 : 0);
    m.str(4, s.name);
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
      m.list(3, 8, 1);
      m.varint(std::strlen(b.spec.name));
      m.s.append(b.spec.name);
      m.i32(4, 0); // UNCOMPRESSED
      m.i64(5, int64_t(gi.rows));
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
    m.str(1, "sqlc:interval_columns");
    m.str(2, intervals);
    m.end();
  }
  m.str(6, "sqlc");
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

} // namespace sqlc
