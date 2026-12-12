// MIT OR Apache-2.0
// A local host for the built plug-in. No registration with coreaudiod.
#include <CoreAudio/AudioServerPlugIn.h>
#include <CoreFoundation/CFPlugInCOM.h>
#include <algorithm>
#include <array>
#include <cassert>
#include <cmath>
#include <cstdio>
#include <cstring>
#include <vector>

int main(int argc, char** argv) {
    assert(argc == 2 || (argc == 3 && std::strcmp(argv[2], "--frames") == 0));
    auto url = CFURLCreateFromFileSystemRepresentation(nullptr, reinterpret_cast<UInt8*>(argv[1]),
                                                      std::strlen(argv[1]), true);
    auto bundle = CFPlugInCreate(nullptr, url);
    assert(bundle);
    const auto types = CFPlugInFindFactoriesForPlugInTypeInPlugIn(kAudioServerPlugInTypeUUID, bundle);
    assert(types && CFArrayGetCount(types) == 1);
    auto factory = static_cast<CFUUIDRef>(CFArrayGetValueAtIndex(types, 0));
    auto object = CFPlugInInstanceCreate(nullptr, factory, kAudioServerPlugInTypeUUID);
    assert(object);
    AudioServerPlugInDriverRef d = nullptr;
    auto raw = static_cast<AudioServerPlugInDriverRef>(object);
    assert((*raw)->QueryInterface(raw, CFUUIDGetUUIDBytes(kAudioServerPlugInDriverInterfaceUUID),
                                  reinterpret_cast<void**>(&d)) == S_OK);
    AudioServerPlugInHostInterface host {};
    auto& api = **d;
    assert(!api.Initialize(d, &host));
    auto read = [&](AudioObjectID id, UInt32 key, auto& result, UInt32 scope = kAudioObjectPropertyScopeGlobal) {
        AudioObjectPropertyAddress a {key, scope, 0};
        assert(api.HasProperty(d, id, 0, &a));
        UInt32 n = 0;
        assert(!api.GetPropertyDataSize(d, id, 0, &a, 0, nullptr, &n));
        assert(n == sizeof(result));
        assert(!api.GetPropertyData(d, id, 0, &a, 0, nullptr, n, &n, &result));
        assert(n == sizeof(result));
    };
    AudioObjectID dev, input, output;
    read(kAudioObjectPlugInObject, kAudioPlugInPropertyDeviceList, dev);
    read(dev, kAudioDevicePropertyStreams, input, kAudioObjectPropertyScopeInput);
    read(dev, kAudioDevicePropertyStreams, output, kAudioObjectPropertyScopeOutput);
    assert(input != output);
    CFStringRef name = nullptr;
    read(dev, kAudioObjectPropertyName, name);
    assert(CFEqual(name, CFSTR("Spante 16")));
    CFRelease(name);
    for (auto stream : {input, output}) {
        AudioStreamBasicDescription fmt {};
        read(stream, kAudioStreamPropertyVirtualFormat, fmt);
        assert(fmt.mSampleRate == 48000 && fmt.mChannelsPerFrame == 16 && fmt.mBytesPerFrame == 64);
        assert(fmt.mFormatID == kAudioFormatLinearPCM && fmt.mFormatFlags == kAudioFormatFlagsNativeFloatPacked);
    }
    assert(!api.StartIO(d, dev, 100));
    assert(!api.StartIO(d, dev, 200));
    Float64 sample;
    UInt64 ticks, seed;
    assert(!api.GetZeroTimeStamp(d, dev, 100, &sample, &ticks, &seed));
    assert(std::isfinite(sample) && ticks && seed);
    constexpr auto put = kAudioServerPlugInIOOperationWriteMix;
    constexpr auto get = kAudioServerPlugInIOOperationReadInput;
    for (auto op : {put, get}) {
        Boolean yes = false, inplace = false;
        assert(!api.WillDoIOOperation(d, dev, 100, op, &yes, &inplace));
        assert(yes && inplace);
    }
    AudioServerPlugInIOCycleInfo cycle {};
    if (argc == 3) {
        // One 64-frame callback of separation between host writes and reads.
        std::array<float, 64 * 16> incoming, previous {}, received;
        size_t blocks = 0;
        while (std::fread(incoming.data(), sizeof(float), incoming.size(), stdin) == incoming.size()) {
            cycle.mOutputTime.mSampleTime = double(blocks * 64);
            cycle.mInputTime.mSampleTime = cycle.mOutputTime.mSampleTime - 64;
            assert(!api.DoIOOperation(d, dev, output, 100, put, 64, &cycle, incoming.data(), nullptr));
            assert(!api.DoIOOperation(d, dev, input, 200, get, 64, &cycle, received.data(), nullptr));
            assert(received == previous);
            previous = incoming;
            ++blocks;
        }
        cycle.mInputTime = cycle.mOutputTime;
        assert(!api.DoIOOperation(d, dev, input, 200, get, 64, &cycle, received.data(), nullptr));
        assert(received == previous && blocks == 3750);
        std::printf("PASS  network to Spante 16   %zu complete device callbacks   %zu matching samples\n",
                    blocks, blocks * received.size());
    }
    unsigned long long words = 0;
    for (const auto n : {32u, 64u, 128u, 256u, 512u, 1024u}) {
        std::vector<float> src(n * 16), dest(n * 16);
        for (unsigned i = 0; i < 250; ++i) {
            cycle.mOutputTime.mSampleTime += n;
            cycle.mInputTime = cycle.mOutputTime;
            for (size_t j = 0; j < src.size(); ++j)
                src[j] = float((j + 41 * i) % 65536 + 1) / 65536;
            assert(!api.DoIOOperation(d, dev, output, 100, put, n, &cycle, src.data(), nullptr));
            assert(!api.DoIOOperation(d, dev, input, 200, get, n, &cycle, dest.data(), nullptr));
            assert(src == dest);
            words += dest.size();
            cycle.mInputTime.mSampleTime -= 16384;
            assert(!api.DoIOOperation(d, dev, input, 200, get, n, &cycle, dest.data(), nullptr));
            for (float x : dest) assert(x == 0);
        }
    }
    assert(!api.StopIO(d, dev, 100));
    assert(!api.StopIO(d, dev, 200));
    assert(!api.StartIO(d, dev, 300));
    std::array<float, 16> silence;
    silence.fill(1);
    cycle.mInputTime = cycle.mOutputTime;
    assert(!api.DoIOOperation(d, dev, input, 300, get, 1, &cycle, silence.data(), nullptr));
    for (float x : silence) assert(x == 0);
    UInt64 newSeed = 0;
    assert(!api.GetZeroTimeStamp(d, dev, 300, &sample, &ticks, &newSeed) && newSeed != seed);
    assert(!api.StopIO(d, dev, 300));
    api.Release(d);
    api.Release(raw);
    CFRelease(types);
    CFRelease(bundle);
    CFRelease(url);
    std::printf("PASS  Spante 16   48 kHz   %llu matching samples   32–1024 frames   stale slots and restart silent\n", words);
}
