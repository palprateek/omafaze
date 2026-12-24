// Optional libcamera add-on for Omafaze (ABI v1).
// Loaded via dlopen from /usr/lib/omafaze/libomafaze_libcamera.so only when
// no V4L2/CAMSS camera is found (or when device=libcamera[:location] is set).
// Never linked directly into omafaze-engine so libcamera SONAME bumps cannot
// break installations that do not need libcamera.
//
// Based on omaFace's libcamera-addon.cpp (MIT, copyright 2026 L0adn9,
// co-authored by Umer Nazir / PR #25).

#include <libcamera/libcamera.h>
#include <sys/mman.h>

#include <algorithm>
#include <chrono>
#include <condition_variable>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <deque>
#include <map>
#include <memory>
#include <mutex>
#include <string>
#include <vector>

namespace lc = libcamera;

extern "C" {

struct OmafazeLibcameraInfo {
  char id[256];
  char model[128];
  int location;  // 0=front, 1=back, 2=external, 3=ir
  int is_ir;
  uint32_t width;
  uint32_t height;
};

int omafaze_libcamera_abi() { return 1; }

}  // extern "C"

namespace {

const lc::PixelFormat kGrey[] = {lc::formats::R8, lc::formats::R10, lc::formats::R12, lc::formats::R16};
const lc::PixelFormat kColour[] = {lc::formats::XRGB8888, lc::formats::RGB888, lc::formats::BGR888,
                                   lc::formats::XBGR8888, lc::formats::YUYV,   lc::formats::NV12};

bool is_grey(const lc::PixelFormat& f) {
  return std::find(std::begin(kGrey), std::end(kGrey), f) != std::end(kGrey);
}

bool is_colour(const lc::PixelFormat& f) {
  return std::find(std::begin(kColour), std::end(kColour), f) != std::end(kColour);
}

lc::CameraManager* manager() {
  static std::unique_ptr<lc::CameraManager> cm;
  static bool tried = false;
  if (!tried) {
    tried = true;
    const char* preload = std::getenv("LD_PRELOAD");
    if (preload && std::strstr(preload, "v4l2-compat")) return nullptr;
    setenv("LIBCAMERA_LOG_LEVELS", "*:ERROR", 0);
    lc::logSetLevel("*", "ERROR");
    auto m = std::make_unique<lc::CameraManager>();
    if (m->start() == 0) cm = std::move(m);
  }
  return cm.get();
}

int location_of(const std::shared_ptr<lc::Camera>& cam, bool ir) {
  if (ir) return 3;
  const auto& props = cam->properties();
  if (auto loc = props.get(lc::properties::Location)) {
    if (*loc == lc::properties::CameraLocationFront) return 0;
    if (*loc == lc::properties::CameraLocationBack) return 1;
  }
  return 2;
}

bool camera_is_ir(const std::shared_ptr<lc::Camera>& cam) {
  auto cfg = cam->generateConfiguration({lc::StreamRole::VideoRecording});
  if (!cfg || cfg->empty()) return false;
  bool any_grey = false, any_colour = false;
  for (const auto& fmt : cfg->at(0).formats().pixelformats()) {
    if (is_grey(fmt)) any_grey = true;
    if (is_colour(fmt)) any_colour = true;
  }
  return any_grey && !any_colour;
}

std::string camera_model(const std::shared_ptr<lc::Camera>& cam) {
  if (auto m = cam->properties().get(lc::properties::Model)) return *m;
  return cam->id();
}

struct Session {
  std::shared_ptr<lc::Camera> cam;
  bool acquired = false;
  bool started = false;
  std::unique_ptr<lc::CameraConfiguration> config;
  std::unique_ptr<lc::FrameBufferAllocator> allocator;
  std::vector<std::unique_ptr<lc::Request>> requests;
  lc::Stream* stream = nullptr;
  lc::PixelFormat format;
  uint32_t width = 0, height = 0, stride = 0;
  lc::Orientation orientation = lc::Orientation::Rotate0;
  bool ir = false;
  std::map<const lc::FrameBuffer*, std::vector<std::pair<const uint8_t*, size_t>>> planes;
  std::vector<std::pair<void*, size_t>> maps;
  std::mutex mu;
  std::condition_variable ready;
  std::deque<lc::Request*> done;

  void completed(lc::Request* req) {
    if (req->status() == lc::Request::RequestCancelled) return;
    {
      std::lock_guard<std::mutex> lock(mu);
      done.push_back(req);
    }
    ready.notify_one();
  }

  void requeue(lc::Request* req) {
    req->reuse(lc::Request::ReuseBuffers);
    cam->queueRequest(req);
  }

  void close() {
    if (started) {
      cam->stop();
      started = false;
    }
    {
      std::lock_guard<std::mutex> lock(mu);
      done.clear();
    }
    requests.clear();
    for (auto& [ptr, len] : maps) munmap(ptr, len);
    maps.clear();
    planes.clear();
    allocator.reset();
    if (acquired) {
      cam->release();
      acquired = false;
    }
  }

  ~Session() { close(); }
};

void convert_to_bgrx(const Session& s, const lc::FrameBuffer* fb, std::vector<uint8_t>& out, uint32_t& ow, uint32_t& oh) {
  auto it = s.planes.find(fb);
  if (it == s.planes.end() || it->second.empty()) {
    ow = oh = 0;
    return;
  }
  const uint8_t* p0 = it->second[0].first;
  size_t len0 = it->second[0].second;
  const uint32_t w = s.width, h = s.height, stride = s.stride;
  std::vector<uint8_t> raw(static_cast<size_t>(w) * h * 4, 0);
  auto clamp_u8 = [](int v) -> uint8_t { return static_cast<uint8_t>(std::clamp(v, 0, 255)); };

  if (s.format == lc::formats::XRGB8888) {
    for (uint32_t y = 0; y < h; y++) {
      size_t off = static_cast<size_t>(y) * stride;
      if (off + static_cast<size_t>(w) * 4 > len0) break;
      std::memcpy(raw.data() + static_cast<size_t>(y) * w * 4, p0 + off, static_cast<size_t>(w) * 4);
    }
  } else if (s.format == lc::formats::XBGR8888) {
    for (uint32_t y = 0; y < h; y++) {
      size_t off = static_cast<size_t>(y) * stride;
      if (off + static_cast<size_t>(w) * 4 > len0) break;
      for (uint32_t x = 0; x < w; x++) {
        const uint8_t* px = p0 + off + x * 4;
        uint8_t* dst = raw.data() + (static_cast<size_t>(y) * w + x) * 4;
        dst[0] = px[2]; dst[1] = px[1]; dst[2] = px[0]; dst[3] = 255;
      }
    }
  } else if (s.format == lc::formats::RGB888 || s.format == lc::formats::BGR888) {
    bool swap = (s.format == lc::formats::RGB888);
    for (uint32_t y = 0; y < h; y++) {
      size_t off = static_cast<size_t>(y) * stride;
      if (off + static_cast<size_t>(w) * 3 > len0) break;
      for (uint32_t x = 0; x < w; x++) {
        const uint8_t* px = p0 + off + x * 3;
        uint8_t* dst = raw.data() + (static_cast<size_t>(y) * w + x) * 4;
        dst[0] = swap ? px[2] : px[0];
        dst[1] = px[1];
        dst[2] = swap ? px[0] : px[2];
        dst[3] = 255;
      }
    }
  } else if (s.format == lc::formats::YUYV) {
    for (uint32_t y = 0; y < h; y++) {
      size_t off = static_cast<size_t>(y) * stride;
      if (off + static_cast<size_t>(w) * 2 > len0) break;
      for (uint32_t x = 0; x + 1 < w; x += 2) {
        int y0 = p0[off + x * 2] - 16, u = p0[off + x * 2 + 1] - 128;
        int y1 = p0[off + x * 2 + 2] - 16, v = p0[off + x * 2 + 3] - 128;
        auto write_px = [&](uint32_t xx, int yy) {
          int c = std::max(yy, 0) * 1220542;
          uint8_t* dst = raw.data() + (static_cast<size_t>(y) * w + xx) * 4;
          dst[0] = clamp_u8((c + 2116026 * u + (1 << 19)) >> 20);
          dst[1] = clamp_u8((c - 409993 * u - 852492 * v + (1 << 19)) >> 20);
          dst[2] = clamp_u8((c + 1673527 * v + (1 << 19)) >> 20);
          dst[3] = 255;
        };
        write_px(x, y0);
        write_px(x + 1, y1);
      }
    }
  } else if (s.format == lc::formats::NV12 && it->second.size() >= 2) {
    const uint8_t* uv = it->second[1].first;
    size_t len_uv = it->second[1].second;
    for (uint32_t y = 0; y < h; y++) {
      size_t yoff = static_cast<size_t>(y) * stride;
      size_t uvoff = static_cast<size_t>(y / 2) * stride;
      if (yoff + w > len0 || uvoff + w > len_uv) break;
      for (uint32_t x = 0; x < w; x++) {
        int yy = std::max<int>(p0[yoff + x] - 16, 0) * 1220542;
        int u = uv[uvoff + (x & ~1u)] - 128;
        int v = uv[uvoff + (x & ~1u) + 1] - 128;
        uint8_t* dst = raw.data() + (static_cast<size_t>(y) * w + x) * 4;
        dst[0] = clamp_u8((yy + 2116026 * u + (1 << 19)) >> 20);
        dst[1] = clamp_u8((yy - 409993 * u - 852492 * v + (1 << 19)) >> 20);
        dst[2] = clamp_u8((yy + 1673527 * v + (1 << 19)) >> 20);
        dst[3] = 255;
      }
    }
  }

  // Downscale to <=640 wide (Surface IPU3 ov5693 streams cleanly at 1280x960
  // while its 2x2 binned 1296x972 mode returns empty payloads).
  uint32_t dw = w, dh = h;
  if (w > 640) {
    dw = 640;
    dh = std::max<uint32_t>(1, h * 640 / w);
  }
  std::vector<uint8_t> scaled(static_cast<size_t>(dw) * dh * 4);
  for (uint32_t y = 0; y < dh; y++) {
    uint32_t sy = y * h / dh;
    for (uint32_t x = 0; x < dw; x++) {
      uint32_t sx = x * w / dw;
      std::memcpy(scaled.data() + (static_cast<size_t>(y) * dw + x) * 4,
                  raw.data() + (static_cast<size_t>(sy) * w + sx) * 4, 4);
    }
  }

  // Apply sensor orientation left undone by the ISP pipeline.
  using O = lc::Orientation;
  bool swap_wh = (s.orientation == O::Rotate90 || s.orientation == O::Rotate270 ||
                  s.orientation == O::Rotate90Mirror || s.orientation == O::Rotate270Mirror);
  ow = swap_wh ? dh : dw;
  oh = swap_wh ? dw : dh;
  out.resize(static_cast<size_t>(ow) * oh * 4);
  for (uint32_t y = 0; y < dh; y++) {
    for (uint32_t x = 0; x < dw; x++) {
      uint32_t dx = x, dy = y;
      switch (s.orientation) {
        case O::Rotate180: dx = dw - 1 - x; dy = dh - 1 - y; break;
        case O::Rotate90: dx = y; dy = dw - 1 - x; break;
        case O::Rotate270: dx = dh - 1 - y; dy = x; break;
        case O::Rotate0Mirror: dx = dw - 1 - x; break;
        case O::Rotate180Mirror: dy = dh - 1 - y; break;
        case O::Rotate90Mirror: dx = y; dy = x; break;
        case O::Rotate270Mirror: dx = dh - 1 - y; dy = dw - 1 - x; break;
        default: break;
      }
      std::memcpy(out.data() + (static_cast<size_t>(dy) * ow + dx) * 4,
                  scaled.data() + (static_cast<size_t>(y) * dw + x) * 4, 4);
    }
  }
}

}  // namespace

extern "C" {

int omafaze_libcamera_list(OmafazeLibcameraInfo* out, int cap) {
  if (!out || cap <= 0) return 0;
  lc::CameraManager* cm = manager();
  if (!cm) return 0;
  int n = 0;
  for (const auto& cam : cm->cameras()) {
    if (n >= cap) break;
    OmafazeLibcameraInfo info{};
    bool ir = camera_is_ir(cam);
    std::snprintf(info.id, sizeof(info.id), "%s", cam->id().c_str());
    std::snprintf(info.model, sizeof(info.model), "%s", camera_model(cam).c_str());
    info.location = location_of(cam, ir);
    info.is_ir = ir ? 1 : 0;
    info.width = 640;
    info.height = 480;
    out[n++] = info;
  }
  return n;
}

void* omafaze_libcamera_open(const char* id, int want_ir, char* err, int err_len) {
  auto fail = [&](const char* msg) -> void* {
    if (err && err_len > 0) std::snprintf(err, err_len, "%s", msg);
    return nullptr;
  };
  lc::CameraManager* cm = manager();
  if (!cm || !id) return fail("libcamera unavailable");
  auto cam = cm->get(id);
  if (!cam) return fail("libcamera camera not found");
  auto s = std::make_unique<Session>();
  s->cam = cam;
  s->ir = want_ir != 0;
  if (cam->acquire() != 0) return fail("camera busy");
  s->acquired = true;
  s->config = cam->generateConfiguration({lc::StreamRole::VideoRecording});
  if (!s->config || s->config->empty()) return fail("camera configuration failed");
  lc::StreamConfiguration& sc = s->config->at(0);
  // Request 1280x960 so Surface Pro 4-6 IPU3 ov5693 reads full sensor mode
  // instead of its broken 2x2 binned mode (omaFace PR #25).
  sc.size = {1280, 960};
  const auto available = sc.formats().pixelformats();
  bool picked = false;
  if (s->ir) {
    for (const auto& f : kGrey) {
      if (std::find(available.begin(), available.end(), f) != available.end()) {
        sc.pixelFormat = f;
        picked = true;
        break;
      }
    }
  } else {
    for (const auto& f : kColour) {
      if (std::find(available.begin(), available.end(), f) != available.end()) {
        sc.pixelFormat = f;
        picked = true;
        break;
      }
    }
  }
  if (!picked) return fail("unsupported libcamera pixel format");
  s->config->orientation = lc::Orientation::Rotate0;
  if (s->config->validate() == lc::CameraConfiguration::Invalid) return fail("invalid camera configuration");
  s->orientation = s->config->orientation;
  if (cam->configure(s->config.get()) != 0) return fail("camera configure failed");
  s->stream = sc.stream();
  s->format = sc.pixelFormat;
  s->width = sc.size.width;
  s->height = sc.size.height;
  s->stride = sc.stride;
  s->allocator = std::make_unique<lc::FrameBufferAllocator>(cam);
  if (s->allocator->allocate(s->stream) < 0) return fail("camera buffer allocation failed");
  const auto& bufs = s->allocator->buffers(s->stream);
  for (const auto& fb : bufs) {
    std::vector<std::pair<const uint8_t*, size_t>> mapped;
    for (const auto& plane : fb->planes()) {
      void* ptr = mmap(nullptr, plane.length, PROT_READ, MAP_SHARED, plane.fd.get(), plane.offset);
      if (ptr == MAP_FAILED) return fail("camera mmap failed");
      s->maps.push_back({ptr, plane.length});
      mapped.push_back({static_cast<const uint8_t*>(ptr), plane.length});
    }
    s->planes[fb.get()] = std::move(mapped);
    auto req = cam->createRequest();
    if (!req || req->addBuffer(s->stream, fb.get()) != 0) return fail("camera request failed");
    s->requests.push_back(std::move(req));
  }
  cam->requestCompleted.connect(s.get(), &Session::completed);
  if (cam->start() != 0) return fail("camera start failed");
  s->started = true;
  for (auto& req : s->requests) cam->queueRequest(req.get());
  return s.release();
}

int omafaze_libcamera_grab(void* ptr, uint8_t* dst, size_t dst_cap, uint32_t* w, uint32_t* h, int* out_grey, int timeout_ms) {
  auto* s = static_cast<Session*>(ptr);
  if (!s || !dst || !w || !h || !out_grey) return -1;
  lc::Request* req = nullptr;
  {
    std::unique_lock<std::mutex> lock(s->mu);
    if (!s->ready.wait_for(lock, std::chrono::milliseconds(timeout_ms), [&] { return !s->done.empty(); })) {
      return 0;
    }
    req = s->done.front();
    s->done.pop_front();
  }
  const lc::FrameBuffer* fb = req->findBuffer(s->stream);
  if (!fb) {
    s->requeue(req);
    return -1;
  }
  std::vector<uint8_t> out;
  uint32_t ow = 0, oh = 0;
  if (s->ir) {
    auto it = s->planes.find(fb);
    if (it != s->planes.end() && !it->second.empty()) {
      const uint8_t* p0 = it->second[0].first;
      size_t len0 = it->second[0].second;
      uint32_t dw = s->width > 640 ? 640 : s->width;
      uint32_t dh = s->width > 640 ? std::max<uint32_t>(1, s->height * 640 / s->width) : s->height;
      ow = dw;
      oh = dh;
      out.assign(static_cast<size_t>(ow) * oh, 0);
      for (uint32_t y = 0; y < dh; y++) {
        uint32_t sy = y * s->height / dh;
        size_t off = static_cast<size_t>(sy) * s->stride;
        if (off >= len0) break;
        for (uint32_t x = 0; x < dw; x++) {
          uint32_t sx = x * s->width / dw;
          if (off + sx < len0) out[static_cast<size_t>(y) * ow + x] = p0[off + sx];
        }
      }
    }
    *out_grey = 1;
  } else {
    convert_to_bgrx(*s, fb, out, ow, oh);
    *out_grey = 0;
  }
  s->requeue(req);
  if (out.empty() || out.size() > dst_cap) return -1;
  std::memcpy(dst, out.data(), out.size());
  *w = ow;
  *h = oh;
  return static_cast<int>(out.size());
}

void omafaze_libcamera_close(void* ptr) { delete static_cast<Session*>(ptr); }

}  // extern "C"
