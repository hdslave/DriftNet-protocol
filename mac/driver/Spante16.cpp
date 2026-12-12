// MIT OR Apache-2.0
// Spante 16 is a fixed-format CoreAudio loopback endpoint. All network,
// conversion and user-interface work stays in the separate application.
#include <CoreAudio/AudioServerPlugIn.h>
#include <CoreFoundation/CFPlugInCOM.h>
#include <mach/mach_time.h>
#include <algorithm>
#include <atomic>
#include <cmath>
#include <cstring>
#include <limits>
#include <mutex>

namespace {
using Driver = AudioServerPlugInDriverRef;
using Address = AudioObjectPropertyAddress;
using Cycle = AudioServerPlugInIOCycleInfo;
using ID = AudioObjectID;
constexpr ID plugin = kAudioObjectPlugInObject, device = 2, input = 3, output = 4;
constexpr UInt32 channels = 16, stride = channels * sizeof(Float32), capacity = 16384;
constexpr Float64 rate = 48000;
constexpr auto invalid = kAudioHardwareIllegalOperationError;
constexpr auto unknown = kAudioHardwareUnknownPropertyError;
constexpr auto badSize = kAudioHardwareBadPropertySizeError;
constexpr OSStatus badObject = kAudioHardwareBadObjectError;
static_assert(std::atomic<UInt64>::is_always_lock_free && std::atomic<UInt32>::is_always_lock_free);
constexpr AudioStreamBasicDescription format = {
    rate, kAudioFormatLinearPCM, kAudioFormatFlagsNativeFloatPacked, stride, 1, stride, channels, 32, 0
};

struct Frame {
    std::atomic_flag busy = ATOMIC_FLAG_INIT;
    UInt64 epoch = 0;
    SInt64 sample = 0;
    Float32 audio[channels] {};
};
Frame ring[capacity];
std::atomic<UInt32> users{0}, activeIn{1}, activeOut{1};
std::atomic<UInt64> origin{0}, epoch{0};
std::atomic<ULONG> refs{1};
std::mutex lifecycle; // only StartIO / StopIO
double ticksPerFrame;
AudioServerPlugInHostRef host;
extern Driver instance;

HRESULT query(void* self, REFIID bytes, LPVOID* out) {
    if (!out) return E_POINTER;
    *out = nullptr;
    auto uuid = CFUUIDCreateFromUUIDBytes(nullptr, bytes);
    const bool match = uuid && (CFEqual(uuid, IUnknownUUID) || CFEqual(uuid, kAudioServerPlugInDriverInterfaceUUID));
    if (uuid) CFRelease(uuid);
    if (self != instance || !match) return E_NOINTERFACE;
    ++refs;
    *out = instance;
    return S_OK;
}
ULONG retain(void*) { return ++refs; }
ULONG release(void*) {
    auto n = refs.load();
    while (n && !refs.compare_exchange_weak(n, n - 1)) {}
    return n ? n - 1 : 0;
}
OSStatus initialize(Driver, AudioServerPlugInHostRef h) {
    mach_timebase_info_data_t t {};
    if (mach_timebase_info(&t) != KERN_SUCCESS || !t.numer || !t.denom) return invalid;
    ticksPerFrame = (1e9 / rate) * t.denom / t.numer;
    host = h;
    origin.store(mach_absolute_time());
    // Touch the fixed backing pages before the audio server starts IO.
    for (auto& f : ring) f.busy.clear();
    return noErr;
}
OSStatus create(Driver, CFDictionaryRef, const AudioServerPlugInClientInfo*, ID*) {
    return kAudioHardwareUnsupportedOperationError;
}
OSStatus destroy(Driver, ID) { return kAudioHardwareUnsupportedOperationError; }
OSStatus client(Driver, ID id, const AudioServerPlugInClientInfo*) { return id == device ? noErr : badObject; }
OSStatus change(Driver, ID id, UInt64, void*) { return id == device ? noErr : badObject; }

// Size inquiries and reads share the same property descriptions.
struct Reply {
    UInt32 room, *used;
    void* data;

    OSStatus copy(const void* src, UInt32 bytes) const {
        if (data && bytes > room) return badSize;
        *used = bytes;
        if (data && bytes) std::memcpy(data, src, bytes);
        return noErr;
    }
    template<class T> OSStatus value(T x) const { return copy(&x, sizeof(x)); }
    OSStatus number(UInt32 x) const { return value(x); }
    OSStatus text(CFStringRef s) const {
        if (data && room >= sizeof(s)) CFRetain(s);
        return value(s);
    }
    OSStatus ids(std::initializer_list<ID> list) const {
        const auto count = data ? std::min<size_t>(list.size(), room / sizeof(ID)) : list.size();
        return copy(list.begin(), UInt32(count * sizeof(ID)));
    }
};

CFStringRef uid() { return CFSTR("com.hdslave.Spante16.device"); }

OSStatus property(ID obj, const Address* a, UInt32 qsize, const void* qualifier, Reply r) {
    if (!a || !r.used) return invalid;
    *r.used = 0;
    if (obj < plugin || obj > output) return badObject;
    const bool stream = obj == input || obj == output;
    const bool in = a->mScope == kAudioObjectPropertyScopeInput;
    const bool out = a->mScope == kAudioObjectPropertyScopeOutput;
    if (a->mElement != kAudioObjectPropertyElementMain) return unknown;
    const auto key = a->mSelector;
    switch (key) {
        case kAudioObjectPropertyBaseClass: return r.number(kAudioObjectClassID);
        case kAudioObjectPropertyClass: return r.number(stream ? UInt32(kAudioStreamClassID) :
            obj == device ? UInt32(kAudioDeviceClassID) : UInt32(kAudioPlugInClassID));
        case kAudioObjectPropertyOwner: return r.number(stream ? device : obj == device ? plugin : kAudioObjectUnknown);
        case kAudioObjectPropertyManufacturer: return r.text(CFSTR("Spante"));
        case kAudioObjectPropertyName:
            if (obj == input) return r.text(CFSTR("Spante tracks"));
            if (obj == output) return r.text(CFSTR("Spante send"));
            return r.text(CFSTR("Spante 16"));
        case kAudioObjectPropertyCustomPropertyInfoList: return r.ids({});
        case kAudioObjectPropertyOwnedObjects:
            if (obj == plugin) return r.ids({device});
            if (stream) return r.ids({});
            if (in) return r.ids({input});
            if (out) return r.ids({output});
            return r.ids({input, output});
        default: break;
    }
    if (obj == plugin) {
        switch (key) {
            case kAudioPlugInPropertyBundleID: return r.text(CFSTR("com.hdslave.Spante16"));
            case kAudioPlugInPropertyResourceBundle: return r.text(CFSTR(""));
            case kAudioPlugInPropertyDeviceList: return r.ids({device});
            case kAudioPlugInPropertyBoxList:
            case kAudioPlugInPropertyClockDeviceList: return r.ids({});
            case kAudioPlugInPropertyTranslateUIDToBox:
            case kAudioPlugInPropertyTranslateUIDToClockDevice: return r.number(kAudioObjectUnknown);
            case kAudioPlugInPropertyTranslateUIDToDevice: {
                CFStringRef s = nullptr;
                if (r.data) {
                    if (qsize != sizeof(s) || !qualifier) return badSize;
                    std::memcpy(&s, qualifier, sizeof(s));
                }
                return r.number(s && CFEqual(uid(), s) ? device : kAudioObjectUnknown);
            }
            default: return unknown;
        }
    }
    if (obj == device) {
        switch (key) {
            case kAudioDevicePropertyDeviceUID: return r.text(uid());
            case kAudioDevicePropertyModelUID: return r.text(CFSTR("com.hdslave.Spante16.model"));
            case kAudioDevicePropertyTransportType: return r.number(kAudioDeviceTransportTypeVirtual);
            case kAudioDevicePropertyRelatedDevices: return r.ids({device});
            case kAudioDevicePropertyDeviceIsAlive:
            case kAudioDevicePropertyClockIsStable: return r.number(1);
            case kAudioDevicePropertyDeviceIsRunning: return r.number(users.load() != 0);
            case kAudioDevicePropertyIsHidden:
            case kAudioDevicePropertyClockDomain:
            case kAudioDevicePropertyDeviceCanBeDefaultDevice:
            case kAudioDevicePropertyDeviceCanBeDefaultSystemDevice:
            case kAudioDevicePropertyLatency:
            case kAudioDevicePropertySafetyOffset: return r.number(0);
            case kAudioDevicePropertyStreams:
                if (in) return r.ids({input});
                if (out) return r.ids({output});
                return r.ids({input, output});
            case kAudioObjectPropertyControlList: return r.ids({});
            case kAudioDevicePropertyNominalSampleRate: return r.value(rate);
            case kAudioDevicePropertyAvailableNominalSampleRates: return r.value(AudioValueRange{rate,rate});
            case kAudioDevicePropertyPreferredChannelsForStereo: return r.ids({1,2});
            case kAudioDevicePropertyPreferredChannelLayout: {
                AudioChannelLayout layout {};
                layout.mChannelLayoutTag = kAudioChannelLayoutTag_DiscreteInOrder | channels;
                return r.copy(&layout, offsetof(AudioChannelLayout, mChannelDescriptions));
            }
            case kAudioDevicePropertyZeroTimeStampPeriod: return r.number(capacity);
            case kAudioDevicePropertyClockAlgorithm: return r.number(kAudioDeviceClockAlgorithmRaw);
            default: return unknown;
        }
    }
    switch (key) {
        case kAudioStreamPropertyIsActive: return r.number((obj == input ? activeIn : activeOut).load());
        case kAudioStreamPropertyDirection: return r.number(obj == input);
        case kAudioStreamPropertyTerminalType: return r.number(kAudioStreamTerminalTypeLine);
        case kAudioStreamPropertyStartingChannel: return r.number(1);
        case kAudioStreamPropertyLatency: return r.number(0);
        case kAudioStreamPropertyVirtualFormat:
        case kAudioStreamPropertyPhysicalFormat: return r.value(format);
        case kAudioStreamPropertyAvailableVirtualFormats:
        case kAudioStreamPropertyAvailablePhysicalFormats: return r.value(AudioStreamRangedDescription{format,{rate,rate}});
        default: return unknown;
    }
}

OSStatus sizeOf(Driver, ID obj, pid_t, const Address* a, UInt32 n, const void* q, UInt32* size) {
    return property(obj, a, n, q, {0, size, nullptr});
}
Boolean has(Driver d, ID obj, pid_t pid, const Address* a) {
    UInt32 size;
    return sizeOf(d, obj, pid, a, 0, nullptr, &size) == noErr;
}
OSStatus writable(Driver d, ID obj, pid_t pid, const Address* a, Boolean* yes) {
    if (!yes) return invalid;
    if (!has(d, obj, pid, a)) return unknown;
    *yes = (obj == input || obj == output) && a->mSelector == kAudioStreamPropertyIsActive;
    return noErr;
}
OSStatus get(Driver, ID obj, pid_t, const Address* a, UInt32 n, const void* q, UInt32 room, UInt32* used, void* data) {
    if (!data && room) return invalid;
    return property(obj, a, n, q, {room, used, data});
}
OSStatus set(Driver d, ID obj, pid_t pid, const Address* a, UInt32, const void*, UInt32 size, const void* data) {
    Boolean ok = false;
    if (auto status = writable(d, obj, pid, a, &ok)) return status;
    if (!ok || !data) return invalid;
    UInt32 on;
    if (size != sizeof(on)) return badSize;
    std::memcpy(&on, data, sizeof(on));
    on = on != 0;
    if ((obj == input ? activeIn : activeOut).exchange(on) != on && host)
        host->PropertiesChanged(host, obj, 1, a);
    return noErr;
}

OSStatus start(Driver, ID id, UInt32) {
    if (id != device) return badObject;
    const std::lock_guard<std::mutex> lock(lifecycle);
    if (users.load() == 0) {
        origin.store(mach_absolute_time());
        ++epoch;
    }
    ++users;
    return noErr;
}
OSStatus stop(Driver, ID id, UInt32) {
    if (id != device) return badObject;
    const std::lock_guard<std::mutex> lock(lifecycle);
    if (!users.load()) return invalid;
    --users;
    return noErr;
}
OSStatus timestamp(Driver, ID id, UInt32, Float64* sample, UInt64* time, UInt64* seed) {
    if (id != device) return badObject;
    if (!sample || !time || !seed || !ticksPerFrame) return invalid;
    const auto base = origin.load();
    const auto now = mach_absolute_time();
    *sample = std::floor(double(now - base) / (ticksPerFrame * capacity)) * capacity;
    *time = base + UInt64(*sample * ticksPerFrame);
    *seed = epoch.load();
    return noErr;
}
OSStatus will(Driver, ID id, UInt32, UInt32 op, Boolean* yes, Boolean* inPlace) {
    if (id != device) return badObject;
    if (!yes || !inPlace) return invalid;
    *yes = op == kAudioServerPlugInIOOperationWriteMix || op == kAudioServerPlugInIOOperationReadInput;
    *inPlace = true;
    return noErr;
}
OSStatus boundary(Driver, ID id, UInt32, UInt32, UInt32, const Cycle*) {
    return id == device ? noErr : badObject;
}

// The HAL supplies input and output times on the same device clock. Use
// their absolute sample positions. There is no second jitter buffer here.
// A slot in use or without a matching write is silent, never old audio.
OSStatus transfer(Driver, ID id, ID stream, UInt32, UInt32 op, UInt32 count, const Cycle* cycle,
                  void* buffer, void*) {
    if (id != device) return badObject;
    const bool write = op == kAudioServerPlugInIOOperationWriteMix;
    if ((!write && op != kAudioServerPlugInIOOperationReadInput) || stream != (write ? output : input))
        return kAudioHardwareUnsupportedOperationError;
    if (!buffer || !cycle || count > capacity) return invalid;
    auto* data = static_cast<Float32*>(buffer);
    const double pos = (write ? cycle->mOutputTime : cycle->mInputTime).mSampleTime;
    if (!std::isfinite(pos) || std::abs(pos) > 9e15) return invalid;
    const auto stamp = static_cast<SInt64>(std::llround(pos));
    const auto current = epoch.load();
    const bool enabled = users.load() && (write ? activeOut : activeIn).load();
    if (!write) std::memset(buffer, 0, size_t(count) * stride);
    if (!enabled) return noErr;
    for (UInt32 i = 0; i < count; ++i) {
        const auto at = stamp + i;
        auto& f = ring[UInt64(at) & (capacity - 1)];
        if (f.busy.test_and_set(std::memory_order_acquire)) continue;
        if (write) {
            f.epoch = current;
            f.sample = at;
            std::memcpy(f.audio, data + channels * i, stride);
        } else if (f.epoch == current && f.sample == at) {
            std::memcpy(data + channels * i, f.audio, stride);
        }
        f.busy.clear(std::memory_order_release);
    }
    return noErr;
}

AudioServerPlugInDriverInterface api = {
    nullptr, query, retain, release, initialize, create, destroy, client, client, change, change,
    has, writable, sizeOf, get, set, start, stop, timestamp, will, boundary, transfer, boundary
};
auto* table = &api;
Driver instance = &table;
} // namespace

extern "C" __attribute__((visibility("default"))) void* SpanteCreate(CFAllocatorRef, CFUUIDRef type) {
    return type && CFEqual(type, kAudioServerPlugInTypeUUID) ? instance : nullptr;
}
