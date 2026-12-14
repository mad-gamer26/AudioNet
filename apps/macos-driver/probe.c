/*
 * probe.c — a dev harness for the AudioNet virtual microphone.
 *
 *   probe list                  list every Core Audio device
 *   probe capture <name> <sec>  capture from the named input device and
 *                               report peak / RMS, proving audio flows
 *
 *   clang -O2 -framework CoreAudio -framework AudioToolbox \
 *         -framework CoreFoundation -o probe probe.c
 */
#include <AudioToolbox/AudioToolbox.h>
#include <CoreAudio/CoreAudio.h>
#include <math.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static CFStringRef CopyStringProp(AudioObjectID obj, AudioObjectPropertySelector sel)
{
    AudioObjectPropertyAddress a = {sel, kAudioObjectPropertyScopeGlobal, kAudioObjectPropertyElementMain};
    CFStringRef s = NULL;
    UInt32 sz = sizeof(s);
    if (AudioObjectGetPropertyData(obj, &a, 0, NULL, &sz, &s) != noErr) {
        return NULL;
    }
    return s;
}

static UInt32 StreamCount(AudioObjectID dev, AudioObjectPropertyScope scope)
{
    AudioObjectPropertyAddress a = {kAudioDevicePropertyStreams, scope, kAudioObjectPropertyElementMain};
    UInt32 sz = 0;
    if (AudioObjectGetPropertyDataSize(dev, &a, 0, NULL, &sz) != noErr) {
        return 0;
    }
    return sz / sizeof(AudioStreamID);
}

static char *CFToC(CFStringRef s, char *buf, size_t n)
{
    buf[0] = 0;
    if (s) {
        CFStringGetCString(s, buf, n, kCFStringEncodingUTF8);
    }
    return buf;
}

static AudioDeviceID *AllDevices(UInt32 *count)
{
    AudioObjectPropertyAddress a = {kAudioHardwarePropertyDevices, kAudioObjectPropertyScopeGlobal,
                                    kAudioObjectPropertyElementMain};
    UInt32 sz = 0;
    AudioObjectGetPropertyDataSize(kAudioObjectSystemObject, &a, 0, NULL, &sz);
    UInt32 n = sz / sizeof(AudioDeviceID);
    AudioDeviceID *ids = malloc(sz);
    AudioObjectGetPropertyData(kAudioObjectSystemObject, &a, 0, NULL, &sz, ids);
    *count = n;
    return ids;
}

static int cmd_list(void)
{
    UInt32 n = 0;
    AudioDeviceID *ids = AllDevices(&n);
    char name[256], uid[256];
    for (UInt32 i = 0; i < n; ++i) {
        CFStringRef cn = CopyStringProp(ids[i], kAudioObjectPropertyName);
        CFStringRef cu = CopyStringProp(ids[i], kAudioDevicePropertyDeviceUID);
        printf("%-28s in=%u out=%u uid=%s\n",
               CFToC(cn, name, sizeof(name)),
               StreamCount(ids[i], kAudioObjectPropertyScopeInput),
               StreamCount(ids[i], kAudioObjectPropertyScopeOutput),
               CFToC(cu, uid, sizeof(uid)));
        if (cn) CFRelease(cn);
        if (cu) CFRelease(cu);
    }
    free(ids);
    return 0;
}

static AudioDeviceID FindByName(const char *want)
{
    UInt32 n = 0;
    AudioDeviceID *ids = AllDevices(&n);
    char name[256];
    AudioDeviceID found = kAudioObjectUnknown;
    for (UInt32 i = 0; i < n; ++i) {
        CFStringRef cn = CopyStringProp(ids[i], kAudioObjectPropertyName);
        CFToC(cn, name, sizeof(name));
        if (cn) CFRelease(cn);
        if (strcmp(name, want) == 0 && StreamCount(ids[i], kAudioObjectPropertyScopeInput) > 0) {
            found = ids[i];
            break;
        }
    }
    free(ids);
    return found;
}

/* ---- capture ---- */
static AudioUnit gUnit;
static float gPeak = 0.0f;
static double gSumSq = 0.0;
static unsigned long long gSamples = 0;

static OSStatus InputCB(void *ref, AudioUnitRenderActionFlags *flags, const AudioTimeStamp *ts,
                        UInt32 bus, UInt32 frames, AudioBufferList *unused)
{
    (void)ref; (void)unused;
    AudioBufferList abl;
    abl.mNumberBuffers = 1;
    abl.mBuffers[0].mNumberChannels = 2;
    abl.mBuffers[0].mDataByteSize = frames * 2 * sizeof(float);
    float *buf = malloc(abl.mBuffers[0].mDataByteSize);
    abl.mBuffers[0].mData = buf;
    OSStatus err = AudioUnitRender(gUnit, flags, ts, bus, frames, &abl);
    if (err == noErr) {
        UInt32 count = frames * 2;
        for (UInt32 i = 0; i < count; ++i) {
            float v = buf[i];
            float a = fabsf(v);
            if (a > gPeak) gPeak = a;
            gSumSq += (double)v * v;
        }
        gSamples += count;
    }
    free(buf);
    return err;
}

static int cmd_capture(const char *name, double seconds)
{
    AudioDeviceID dev = FindByName(name);
    if (dev == kAudioObjectUnknown) {
        fprintf(stderr, "input device '%s' not found\n", name);
        return 2;
    }
    AudioComponentDescription desc = {kAudioUnitType_Output, kAudioUnitSubType_HALOutput,
                                      kAudioUnitManufacturer_Apple, 0, 0};
    AudioComponent comp = AudioComponentFindNext(NULL, &desc);
    AudioComponentInstanceNew(comp, &gUnit);

    UInt32 one = 1, zero = 0;
    AudioUnitSetProperty(gUnit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Input, 1, &one, sizeof(one));
    AudioUnitSetProperty(gUnit, kAudioOutputUnitProperty_EnableIO, kAudioUnitScope_Output, 0, &zero, sizeof(zero));
    AudioUnitSetProperty(gUnit, kAudioOutputUnitProperty_CurrentDevice, kAudioUnitScope_Global, 0, &dev, sizeof(dev));

    AudioStreamBasicDescription fmt = {0};
    fmt.mSampleRate = 48000;
    fmt.mFormatID = kAudioFormatLinearPCM;
    fmt.mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagsNativeEndian | kAudioFormatFlagIsPacked;
    fmt.mBytesPerPacket = 2 * sizeof(float);
    fmt.mFramesPerPacket = 1;
    fmt.mBytesPerFrame = 2 * sizeof(float);
    fmt.mChannelsPerFrame = 2;
    fmt.mBitsPerChannel = 32;
    AudioUnitSetProperty(gUnit, kAudioUnitProperty_StreamFormat, kAudioUnitScope_Output, 1, &fmt, sizeof(fmt));

    AURenderCallbackStruct cb = {InputCB, NULL};
    AudioUnitSetProperty(gUnit, kAudioOutputUnitProperty_SetInputCallback, kAudioUnitScope_Global, 0, &cb, sizeof(cb));

    OSStatus err = AudioUnitInitialize(gUnit);
    if (err != noErr) {
        fprintf(stderr, "AudioUnitInitialize failed: %d\n", (int)err);
        return 3;
    }
    err = AudioOutputUnitStart(gUnit);
    if (err != noErr) {
        fprintf(stderr, "AudioOutputUnitStart failed: %d\n", (int)err);
        return 3;
    }
    usleep((useconds_t)(seconds * 1e6));
    AudioOutputUnitStop(gUnit);
    AudioUnitUninitialize(gUnit);

    double rms = gSamples ? sqrt(gSumSq / (double)gSamples) : 0.0;
    printf("captured %.1fs from '%s': samples=%llu peak=%.4f rms=%.4f\n",
           seconds, name, gSamples, gPeak, rms);
    printf("%s\n", (gPeak > 0.01) ? "SIGNAL PRESENT" : "SILENT");
    return 0;
}

int main(int argc, char **argv)
{
    if (argc >= 2 && strcmp(argv[1], "list") == 0) {
        return cmd_list();
    }
    if (argc >= 4 && strcmp(argv[1], "capture") == 0) {
        return cmd_capture(argv[2], atof(argv[3]));
    }
    fprintf(stderr, "usage: probe list | probe capture <name> <seconds>\n");
    return 1;
}
