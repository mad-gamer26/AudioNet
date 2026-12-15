/*
 * AudioNetDriver.c — a Core Audio AudioServerPlugIn that publishes one
 * input-only device, "AudioNet", so other apps can pick it as a microphone.
 *
 * The device has an input stream and no output stream: it is a microphone,
 * not a loopback cable. Its audio comes entirely from a POSIX shared-memory
 * ring that the AudioNet app fills (see audionet_shm.h). When no app is
 * feeding the ring the microphone is simply silent.
 *
 * The plugin runs inside coreaudiod. It owns a single device, which owns a
 * single input stream. There is no box and there are no controls: the
 * smallest object graph that a virtual microphone needs.
 *
 * Structure follows Apple's AudioServerPlugIn model (the NullAudio sample):
 * a COM-style driver interface of function pointers, a flat object model
 * addressed by AudioObjectID, and property get/set plus an IO path driven
 * by zero timestamps.
 */

#include <CoreAudio/AudioServerPlugIn.h>
#include <dispatch/dispatch.h>
#include <mach/mach_time.h>
#include <os/log.h>
#include <pthread.h>
#include <stdatomic.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <fcntl.h>
#include <unistd.h>

#include "audionet_shm.h"

#define LOG(fmt, ...) os_log(OS_LOG_DEFAULT, "AudioNetDriver: " fmt, ##__VA_ARGS__)

/* ------------------------------------------------------------------ */
/* Object model                                                        */
/* ------------------------------------------------------------------ */

enum {
    kObjectID_PlugIn = kAudioObjectPlugInObject, /* 1 */
    kObjectID_Device = 2,
    kObjectID_Stream_Input = 3,
};

#define kDeviceName "AudioNet"
#define kDeviceManufacturer "AudioNet"
#define kDeviceUID "AudioNetVirtualMicrophone:1"
#define kDeviceModelUID "AudioNetVirtualMicrophoneModel"
#define kBoxUID "AudioNetVirtualMicrophoneBox"

/* ------------------------------------------------------------------ */
/* Driver state                                                        */
/* ------------------------------------------------------------------ */

static AudioServerPlugInDriverRef gInstance = NULL;
static AudioServerPlugInHostRef gHost = NULL;
static UInt32 gRefCount = 0;

/* Guards the mutable device state below. */
static pthread_mutex_t gMutex = PTHREAD_MUTEX_INITIALIZER;
static UInt64 gIOCount = 0;          /* devices started IO */
static Float64 gSampleRate = AUDIONET_SAMPLE_RATE;
static UInt64 gAnchorHostTime = 0;   /* host time at the StartIO anchor */
static Float64 gAnchorSampleTime = 0;
static UInt64 gHostTicksPerRing = 0; /* host ticks in one ring period */
static UInt64 gNumberTimeStamps = 0;

/* Shared-memory ring (reader side). The pointer is published atomically by
 * the monitor thread (below) and read without a lock on the IO thread. */
static int gShmFd = -1;                      /* monitor thread only */
static ino_t gShmInode = 0;                  /* monitor thread only */
static audionet_shm_t *_Atomic gShm = NULL;
static pthread_t gMonitorThread;
static int gMonitorStarted = 0;
static UInt64 gReadFrame = 0;        /* device read cursor, in frames */
static int gNeedResync = 1;
static UInt64 gCycleStart = 0;       /* ring position all clients read this IO cycle */
static UInt64 gLastCycle = 0;        /* mIOCycleCounter of the last cursor advance */
static int gCycleValid = 0;          /* whether gLastCycle/gCycleStart are valid */
#if AUDIONET_DRIVER_DEBUG
static UInt64 gDbgResyncs = 0, gDbgAdvances = 0, gDbgFrames = 0, gDbgCalls = 0;
#endif

/* host-time units helpers */
static double gHostTicksPerSecond = 0.0;

/* ------------------------------------------------------------------ */
/* Shared memory                                                       */
/* ------------------------------------------------------------------ */

/* Is a mapped ring present and initialised by a writer? */
static int ShmReady(const audionet_shm_t *shm)
{
    return shm != NULL && shm->magic == AUDIONET_SHM_MAGIC &&
           shm->version == AUDIONET_SHM_VERSION &&
           shm->ring_frames == AUDIONET_RING_FRAMES;
}

/*
 * Keep the shared ring mapped whenever the writer's object exists, so the
 * mapping does not depend on which of the producer (AudioNet) or consumer
 * (a recording app) starts first. Runs off the IO path.
 *
 * On a fresh object (a new inode, after the writer was reinstalled) we map
 * the new one and publish it atomically; we never unmap the old mapping,
 * because the IO thread may be reading it without a lock. Remaps happen
 * only when the writer recreates its object, which it does not do in normal
 * use, so nothing accumulates in practice.
 */
static void ShmPoll(void)
{
    int fd = shm_open(AUDIONET_SHM_NAME, O_RDONLY, 0);
    if (fd < 0) {
        return; /* no writer yet */
    }
    struct stat st;
    if (fstat(fd, &st) != 0) {
        close(fd);
        return;
    }
    if (gShmFd >= 0 && st.st_ino == gShmInode) {
        close(fd); /* already mapped to this object */
        return;
    }
    void *p = mmap(NULL, sizeof(audionet_shm_t), PROT_READ, MAP_SHARED, fd, 0);
    if (p == MAP_FAILED) {
        close(fd);
        return;
    }
    if (gShmFd >= 0) {
        close(gShmFd); /* old mapping is intentionally left in place */
    }
    gShmFd = fd;
    gShmInode = st.st_ino;
    atomic_store_explicit(&gShm, (audionet_shm_t *)p, memory_order_release);
    LOG("mapped shared memory; magic=0x%x version=%u",
        ((audionet_shm_t *)p)->magic, ((audionet_shm_t *)p)->version);
}

static void *MonitorMain(void *arg)
{
    (void)arg;
    for (;;) {
        ShmPoll();
        usleep(500000); /* 0.5 s */
    }
    return NULL;
}

/* ------------------------------------------------------------------ */
/* COM plumbing                                                        */
/* ------------------------------------------------------------------ */

static HRESULT QueryInterface(void *inDriver, REFIID inUUID, LPVOID *outInterface)
{
    if (inDriver != gInstance || outInterface == NULL) {
        return kAudioHardwareIllegalOperationError;
    }
    CFUUIDRef req = CFUUIDCreateFromUUIDBytes(NULL, inUUID);
    int ok = CFEqual(req, IUnknownUUID) ||
             CFEqual(req, kAudioServerPlugInDriverInterfaceUUID);
    CFRelease(req);
    if (!ok) {
        return E_NOINTERFACE;
    }
    pthread_mutex_lock(&gMutex);
    ++gRefCount;
    pthread_mutex_unlock(&gMutex);
    *outInterface = gInstance;
    return S_OK;
}

static ULONG AddRef(void *inDriver)
{
    if (inDriver != gInstance) {
        return 0;
    }
    pthread_mutex_lock(&gMutex);
    ULONG r = (gRefCount < UINT32_MAX) ? ++gRefCount : gRefCount;
    pthread_mutex_unlock(&gMutex);
    return r;
}

static ULONG Release(void *inDriver)
{
    if (inDriver != gInstance) {
        return 0;
    }
    pthread_mutex_lock(&gMutex);
    ULONG r = (gRefCount > 0) ? --gRefCount : 0;
    pthread_mutex_unlock(&gMutex);
    return r;
}

/* ------------------------------------------------------------------ */
/* Initialize / device lifecycle                                       */
/* ------------------------------------------------------------------ */

static OSStatus Initialize(AudioServerPlugInDriverRef inDriver, AudioServerPlugInHostRef inHost)
{
    if (inDriver != gInstance) {
        return kAudioHardwareBadObjectError;
    }
    gHost = inHost;

    struct mach_timebase_info tb;
    mach_timebase_info(&tb);
    gHostTicksPerSecond = (1.0e9 * (double)tb.denom) / (double)tb.numer;
    gHostTicksPerRing =
        (UInt64)((AUDIONET_RING_FRAMES / gSampleRate) * gHostTicksPerSecond);
    LOG("Initialize: ticks/sec=%.0f ticks/ring=%llu", gHostTicksPerSecond, gHostTicksPerRing);

    if (!gMonitorStarted) {
        pthread_attr_t attr;
        pthread_attr_init(&attr);
        pthread_attr_setdetachstate(&attr, PTHREAD_CREATE_DETACHED);
        if (pthread_create(&gMonitorThread, &attr, MonitorMain, NULL) == 0) {
            gMonitorStarted = 1;
        }
        pthread_attr_destroy(&attr);
    }
    return 0;
}

static OSStatus CreateDevice(AudioServerPlugInDriverRef inDriver, CFDictionaryRef inDescription,
                             const AudioServerPlugInClientInfo *inClientInfo, AudioObjectID *outDeviceObjectID)
{
    (void)inDriver; (void)inDescription; (void)inClientInfo; (void)outDeviceObjectID;
    return kAudioHardwareUnsupportedOperationError; /* our device is static */
}

static OSStatus DestroyDevice(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID)
{
    (void)inDriver; (void)inDeviceObjectID;
    return kAudioHardwareUnsupportedOperationError;
}

static OSStatus AddDeviceClient(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID,
                                const AudioServerPlugInClientInfo *inClientInfo)
{
    (void)inDriver; (void)inDeviceObjectID; (void)inClientInfo;
    return 0;
}

static OSStatus RemoveDeviceClient(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID,
                                   const AudioServerPlugInClientInfo *inClientInfo)
{
    (void)inDriver; (void)inDeviceObjectID; (void)inClientInfo;
    return 0;
}

static OSStatus PerformDeviceConfigurationChange(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID,
                                                 UInt64 inChangeAction, void *inChangeInfo)
{
    (void)inDriver; (void)inDeviceObjectID; (void)inChangeAction; (void)inChangeInfo;
    return 0;
}

static OSStatus AbortDeviceConfigurationChange(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID,
                                               UInt64 inChangeAction, void *inChangeInfo)
{
    (void)inDriver; (void)inDeviceObjectID; (void)inChangeAction; (void)inChangeInfo;
    return 0;
}

/* ------------------------------------------------------------------ */
/* Property helpers                                                    */
/* ------------------------------------------------------------------ */

static CFStringRef CopyDeviceName(void) { return CFSTR(kDeviceName); }

/* The stereo 48 kHz Float32 packed format the device presents. */
static void FillFormat(AudioStreamBasicDescription *f)
{
    f->mSampleRate = gSampleRate;
    f->mFormatID = kAudioFormatLinearPCM;
    f->mFormatFlags = kAudioFormatFlagIsFloat | kAudioFormatFlagsNativeEndian |
                      kAudioFormatFlagIsPacked;
    f->mBytesPerPacket = AUDIONET_CHANNELS * sizeof(Float32);
    f->mFramesPerPacket = 1;
    f->mBytesPerFrame = AUDIONET_CHANNELS * sizeof(Float32);
    f->mChannelsPerFrame = AUDIONET_CHANNELS;
    f->mBitsPerChannel = 8 * sizeof(Float32);
    f->mReserved = 0;
}

/* ------------------------------------------------------------------ */
/* HasProperty                                                         */
/* ------------------------------------------------------------------ */

static Boolean HasProperty(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID,
                           pid_t inClientProcessID, const AudioObjectPropertyAddress *inAddress)
{
    (void)inDriver; (void)inClientProcessID;
    if (inAddress == NULL) {
        return false;
    }
    switch (inObjectID) {
    case kObjectID_PlugIn:
        switch (inAddress->mSelector) {
        case kAudioObjectPropertyBaseClass:
        case kAudioObjectPropertyClass:
        case kAudioObjectPropertyOwner:
        case kAudioObjectPropertyManufacturer:
        case kAudioObjectPropertyOwnedObjects:
        case kAudioPlugInPropertyDeviceList:
        case kAudioPlugInPropertyTranslateUIDToDevice:
        case kAudioPlugInPropertyResourceBundle:
            return true;
        }
        return false;

    case kObjectID_Device:
        switch (inAddress->mSelector) {
        case kAudioObjectPropertyBaseClass:
        case kAudioObjectPropertyClass:
        case kAudioObjectPropertyOwner:
        case kAudioObjectPropertyName:
        case kAudioObjectPropertyManufacturer:
        case kAudioObjectPropertyOwnedObjects:
        case kAudioDevicePropertyDeviceUID:
        case kAudioDevicePropertyModelUID:
        case kAudioDevicePropertyTransportType:
        case kAudioDevicePropertyRelatedDevices:
        case kAudioDevicePropertyClockDomain:
        case kAudioDevicePropertyDeviceIsAlive:
        case kAudioDevicePropertyDeviceIsRunning:
        case kAudioDevicePropertyDeviceCanBeDefaultDevice:
        case kAudioDevicePropertyDeviceCanBeDefaultSystemDevice:
        case kAudioDevicePropertyLatency:
        case kAudioDevicePropertyStreams:
        case kAudioObjectPropertyControlList:
        case kAudioDevicePropertySafetyOffset:
        case kAudioDevicePropertyNominalSampleRate:
        case kAudioDevicePropertyAvailableNominalSampleRates:
        case kAudioDevicePropertyIsHidden:
        case kAudioDevicePropertyZeroTimeStampPeriod:
        case kAudioDevicePropertyIcon:
        case kAudioDevicePropertyPreferredChannelsForStereo:
        case kAudioDevicePropertyPreferredChannelLayout:
            return true;
        }
        return false;

    case kObjectID_Stream_Input:
        switch (inAddress->mSelector) {
        case kAudioObjectPropertyBaseClass:
        case kAudioObjectPropertyClass:
        case kAudioObjectPropertyOwner:
        case kAudioObjectPropertyOwnedObjects:
        case kAudioStreamPropertyIsActive:
        case kAudioStreamPropertyDirection:
        case kAudioStreamPropertyTerminalType:
        case kAudioStreamPropertyStartingChannel:
        case kAudioStreamPropertyLatency:
        case kAudioStreamPropertyVirtualFormat:
        case kAudioStreamPropertyPhysicalFormat:
        case kAudioStreamPropertyAvailableVirtualFormats:
        case kAudioStreamPropertyAvailablePhysicalFormats:
            return true;
        }
        return false;
    }
    return false;
}

static OSStatus IsPropertySettable(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID,
                                   pid_t inClientProcessID, const AudioObjectPropertyAddress *inAddress,
                                   Boolean *outIsSettable)
{
    (void)inDriver; (void)inClientProcessID;
    if (inAddress == NULL || outIsSettable == NULL) {
        return kAudioHardwareIllegalOperationError;
    }
    /* Everything we expose is read-only except the nominal sample rate and
     * stream active flag, which we accept but never actually change. */
    switch (inObjectID) {
    case kObjectID_Device:
        *outIsSettable = (inAddress->mSelector == kAudioDevicePropertyNominalSampleRate);
        return 0;
    case kObjectID_Stream_Input:
        *outIsSettable = (inAddress->mSelector == kAudioStreamPropertyIsActive);
        return 0;
    default:
        *outIsSettable = false;
        return 0;
    }
}

/* Forward declaration; the size and data getters share one implementation. */
static OSStatus GetPropertyData(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID,
                                pid_t inClientProcessID, const AudioObjectPropertyAddress *inAddress,
                                UInt32 inQualifierDataSize, const void *inQualifierData,
                                UInt32 inDataSize, UInt32 *outDataSize, void *outData);

static OSStatus GetPropertyDataSize(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID,
                                    pid_t inClientProcessID, const AudioObjectPropertyAddress *inAddress,
                                    UInt32 inQualifierDataSize, const void *inQualifierData,
                                    UInt32 *outDataSize)
{
    /* Ask the data getter with a NULL buffer: it writes the size. */
    return GetPropertyData(inDriver, inObjectID, inClientProcessID, inAddress,
                           inQualifierDataSize, inQualifierData, 0, outDataSize, NULL);
}

/* Convenience for returning a scalar of type T. */
#define RETURN_SCALAR(T, VAL)                                                  \
    do {                                                                       \
        if (outDataSize) {                                                     \
            *outDataSize = sizeof(T);                                          \
        }                                                                      \
        if (outData && inDataSize >= sizeof(T)) {                              \
            *(T *)outData = (VAL);                                             \
        }                                                                      \
        return 0;                                                              \
    } while (0)

static OSStatus GetPropertyData(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID,
                                pid_t inClientProcessID, const AudioObjectPropertyAddress *inAddress,
                                UInt32 inQualifierDataSize, const void *inQualifierData,
                                UInt32 inDataSize, UInt32 *outDataSize, void *outData)
{
    (void)inDriver; (void)inClientProcessID; (void)inQualifierDataSize; (void)inQualifierData;
    if (inAddress == NULL || outDataSize == NULL) {
        return kAudioHardwareIllegalOperationError;
    }

    switch (inObjectID) {
    /* ---------------- PlugIn ---------------- */
    case kObjectID_PlugIn:
        switch (inAddress->mSelector) {
        case kAudioObjectPropertyBaseClass:
            RETURN_SCALAR(AudioClassID, kAudioObjectClassID);
        case kAudioObjectPropertyClass:
            RETURN_SCALAR(AudioClassID, kAudioPlugInClassID);
        case kAudioObjectPropertyOwner:
            RETURN_SCALAR(AudioObjectID, kAudioObjectUnknown);
        case kAudioObjectPropertyManufacturer:
            RETURN_SCALAR(CFStringRef, CFSTR(kDeviceManufacturer));
        case kAudioObjectPropertyOwnedObjects:
        case kAudioPlugInPropertyDeviceList: {
            *outDataSize = sizeof(AudioObjectID);
            if (outData && inDataSize >= sizeof(AudioObjectID)) {
                ((AudioObjectID *)outData)[0] = kObjectID_Device;
            }
            return 0;
        }
        case kAudioPlugInPropertyTranslateUIDToDevice: {
            RETURN_SCALAR(AudioObjectID, kObjectID_Device);
        }
        case kAudioPlugInPropertyResourceBundle:
            RETURN_SCALAR(CFStringRef, CFSTR(""));
        }
        break;

    /* ---------------- Device ---------------- */
    case kObjectID_Device:
        switch (inAddress->mSelector) {
        case kAudioObjectPropertyBaseClass:
            RETURN_SCALAR(AudioClassID, kAudioObjectClassID);
        case kAudioObjectPropertyClass:
            RETURN_SCALAR(AudioClassID, kAudioDeviceClassID);
        case kAudioObjectPropertyOwner:
            RETURN_SCALAR(AudioObjectID, kObjectID_PlugIn);
        case kAudioObjectPropertyName:
            RETURN_SCALAR(CFStringRef, CopyDeviceName());
        case kAudioObjectPropertyManufacturer:
            RETURN_SCALAR(CFStringRef, CFSTR(kDeviceManufacturer));
        case kAudioObjectPropertyOwnedObjects:
        case kAudioDevicePropertyStreams: {
            /* Input stream only, on any scope but output. */
            UInt32 n = (inAddress->mScope == kAudioObjectPropertyScopeOutput) ? 0 : 1;
            *outDataSize = n * sizeof(AudioObjectID);
            if (outData && n > 0 && inDataSize >= sizeof(AudioObjectID)) {
                ((AudioObjectID *)outData)[0] = kObjectID_Stream_Input;
            }
            return 0;
        }
        case kAudioObjectPropertyControlList:
            *outDataSize = 0;
            return 0;
        case kAudioDevicePropertyDeviceUID:
            RETURN_SCALAR(CFStringRef, CFSTR(kDeviceUID));
        case kAudioDevicePropertyModelUID:
            RETURN_SCALAR(CFStringRef, CFSTR(kDeviceModelUID));
        case kAudioDevicePropertyTransportType:
            RETURN_SCALAR(UInt32, kAudioDeviceTransportTypeVirtual);
        case kAudioDevicePropertyRelatedDevices: {
            *outDataSize = sizeof(AudioObjectID);
            if (outData && inDataSize >= sizeof(AudioObjectID)) {
                ((AudioObjectID *)outData)[0] = kObjectID_Device;
            }
            return 0;
        }
        case kAudioDevicePropertyClockDomain:
            RETURN_SCALAR(UInt32, 0);
        case kAudioDevicePropertyDeviceIsAlive:
            RETURN_SCALAR(UInt32, 1);
        case kAudioDevicePropertyDeviceIsRunning: {
            pthread_mutex_lock(&gMutex);
            UInt32 running = (gIOCount > 0) ? 1 : 0;
            pthread_mutex_unlock(&gMutex);
            RETURN_SCALAR(UInt32, running);
        }
        case kAudioDevicePropertyDeviceCanBeDefaultDevice:
            /* Can be the default input, never the default output. */
            RETURN_SCALAR(UInt32, (inAddress->mScope == kAudioObjectPropertyScopeOutput) ? 0 : 1);
        case kAudioDevicePropertyDeviceCanBeDefaultSystemDevice:
            RETURN_SCALAR(UInt32, (inAddress->mScope == kAudioObjectPropertyScopeOutput) ? 0 : 1);
        case kAudioDevicePropertyLatency:
            RETURN_SCALAR(UInt32, 0);
        case kAudioDevicePropertySafetyOffset:
            RETURN_SCALAR(UInt32, 0);
        case kAudioDevicePropertyNominalSampleRate:
            RETURN_SCALAR(Float64, gSampleRate);
        case kAudioDevicePropertyAvailableNominalSampleRates: {
            *outDataSize = sizeof(AudioValueRange);
            if (outData && inDataSize >= sizeof(AudioValueRange)) {
                AudioValueRange *r = (AudioValueRange *)outData;
                r->mMinimum = AUDIONET_SAMPLE_RATE;
                r->mMaximum = AUDIONET_SAMPLE_RATE;
            }
            return 0;
        }
        case kAudioDevicePropertyIsHidden:
            RETURN_SCALAR(UInt32, 0);
        case kAudioDevicePropertyZeroTimeStampPeriod:
            RETURN_SCALAR(UInt32, AUDIONET_RING_FRAMES);
        case kAudioDevicePropertyPreferredChannelsForStereo: {
            *outDataSize = 2 * sizeof(UInt32);
            if (outData && inDataSize >= 2 * sizeof(UInt32)) {
                ((UInt32 *)outData)[0] = 1;
                ((UInt32 *)outData)[1] = 2;
            }
            return 0;
        }
        case kAudioDevicePropertyPreferredChannelLayout: {
            UInt32 sz = offsetof(AudioChannelLayout, mChannelDescriptions) +
                        AUDIONET_CHANNELS * sizeof(AudioChannelDescription);
            *outDataSize = sz;
            if (outData && inDataSize >= sz) {
                AudioChannelLayout *l = (AudioChannelLayout *)outData;
                memset(l, 0, sz);
                l->mChannelLayoutTag = kAudioChannelLayoutTag_UseChannelDescriptions;
                l->mNumberChannelDescriptions = AUDIONET_CHANNELS;
                l->mChannelDescriptions[0].mChannelLabel = kAudioChannelLabel_Left;
                l->mChannelDescriptions[1].mChannelLabel = kAudioChannelLabel_Right;
            }
            return 0;
        }
        }
        break;

    /* ---------------- Input stream ---------------- */
    case kObjectID_Stream_Input:
        switch (inAddress->mSelector) {
        case kAudioObjectPropertyBaseClass:
            RETURN_SCALAR(AudioClassID, kAudioObjectClassID);
        case kAudioObjectPropertyClass:
            RETURN_SCALAR(AudioClassID, kAudioStreamClassID);
        case kAudioObjectPropertyOwner:
            RETURN_SCALAR(AudioObjectID, kObjectID_Device);
        case kAudioObjectPropertyOwnedObjects:
            *outDataSize = 0;
            return 0;
        case kAudioStreamPropertyIsActive:
            RETURN_SCALAR(UInt32, 1);
        case kAudioStreamPropertyDirection:
            RETURN_SCALAR(UInt32, 1); /* 1 = input */
        case kAudioStreamPropertyTerminalType:
            RETURN_SCALAR(UInt32, kAudioStreamTerminalTypeMicrophone);
        case kAudioStreamPropertyStartingChannel:
            RETURN_SCALAR(UInt32, 1);
        case kAudioStreamPropertyLatency:
            RETURN_SCALAR(UInt32, 0);
        case kAudioStreamPropertyVirtualFormat:
        case kAudioStreamPropertyPhysicalFormat: {
            *outDataSize = sizeof(AudioStreamBasicDescription);
            if (outData && inDataSize >= sizeof(AudioStreamBasicDescription)) {
                FillFormat((AudioStreamBasicDescription *)outData);
            }
            return 0;
        }
        case kAudioStreamPropertyAvailableVirtualFormats:
        case kAudioStreamPropertyAvailablePhysicalFormats: {
            *outDataSize = sizeof(AudioStreamRangedDescription);
            if (outData && inDataSize >= sizeof(AudioStreamRangedDescription)) {
                AudioStreamRangedDescription *d = (AudioStreamRangedDescription *)outData;
                FillFormat(&d->mFormat);
                d->mSampleRateRange.mMinimum = AUDIONET_SAMPLE_RATE;
                d->mSampleRateRange.mMaximum = AUDIONET_SAMPLE_RATE;
            }
            return 0;
        }
        }
        break;
    }
    return kAudioHardwareUnknownPropertyError;
}

static OSStatus SetPropertyData(AudioServerPlugInDriverRef inDriver, AudioObjectID inObjectID,
                                pid_t inClientProcessID, const AudioObjectPropertyAddress *inAddress,
                                UInt32 inQualifierDataSize, const void *inQualifierData,
                                UInt32 inDataSize, const void *inData)
{
    (void)inDriver; (void)inObjectID; (void)inClientProcessID; (void)inAddress;
    (void)inQualifierDataSize; (void)inQualifierData; (void)inDataSize; (void)inData;
    /* The only settable properties (sample rate, stream active) are fixed:
     * accept the write silently so clients do not error. */
    return 0;
}

/* ------------------------------------------------------------------ */
/* IO                                                                  */
/* ------------------------------------------------------------------ */

static OSStatus StartIO(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt32 inClientID)
{
    (void)inDriver; (void)inDeviceObjectID; (void)inClientID;
    pthread_mutex_lock(&gMutex);
    if (gIOCount == 0) {
        /* The monitor thread keeps the ring mapped; here we only anchor the
         * clock and start the read cursor fresh. */
        gNumberTimeStamps = 0;
        gAnchorHostTime = mach_absolute_time();
        gAnchorSampleTime = 0;
        gReadFrame = 0;
        gNeedResync = 1;
        gCycleValid = 0;
        gCycleStart = 0;
    }
    ++gIOCount;
    pthread_mutex_unlock(&gMutex);
    LOG("StartIO (clients=%llu)", gIOCount);
    return 0;
}

static OSStatus StopIO(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID, UInt32 inClientID)
{
    (void)inDriver; (void)inDeviceObjectID; (void)inClientID;
    pthread_mutex_lock(&gMutex);
    if (gIOCount > 0) {
        --gIOCount;
    }
    pthread_mutex_unlock(&gMutex);
    LOG("StopIO (clients=%llu)", gIOCount);
    return 0;
}

static OSStatus GetZeroTimeStamp(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID,
                                 UInt32 inClientID, Float64 *outSampleTime, UInt64 *outHostTime,
                                 UInt64 *outSeed)
{
    (void)inDriver; (void)inDeviceObjectID; (void)inClientID;
    pthread_mutex_lock(&gMutex);
    UInt64 now = mach_absolute_time();
    /* How many ring periods have elapsed since the anchor. */
    UInt64 elapsed = now - gAnchorHostTime;
    UInt64 periods = (gHostTicksPerRing > 0) ? (elapsed / gHostTicksPerRing) : 0;
    if (periods > gNumberTimeStamps) {
        gNumberTimeStamps = periods;
        gAnchorSampleTime = (Float64)(periods * AUDIONET_RING_FRAMES);
    }
    if (outSampleTime) {
        *outSampleTime = gAnchorSampleTime;
    }
    if (outHostTime) {
        *outHostTime = gAnchorHostTime + gNumberTimeStamps * gHostTicksPerRing;
    }
    if (outSeed) {
        *outSeed = 1;
    }
    pthread_mutex_unlock(&gMutex);
    return 0;
}

static OSStatus WillDoIOOperation(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID,
                                  UInt32 inClientID, UInt32 inOperationID, Boolean *outWillDo,
                                  Boolean *outWillDoInPlace)
{
    (void)inDriver; (void)inDeviceObjectID; (void)inClientID;
    Boolean will = (inOperationID == kAudioServerPlugInIOOperationReadInput);
    if (outWillDo) {
        *outWillDo = will;
    }
    if (outWillDoInPlace) {
        *outWillDoInPlace = true;
    }
    return 0;
}

static OSStatus BeginIOOperation(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID,
                                 UInt32 inClientID, UInt32 inOperationID, UInt32 inIOBufferFrameSize,
                                 const AudioServerPlugInIOCycleInfo *inIOCycleInfo)
{
    (void)inDriver; (void)inDeviceObjectID; (void)inClientID; (void)inOperationID;
    (void)inIOBufferFrameSize; (void)inIOCycleInfo;
    return 0;
}

static OSStatus EndIOOperation(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID,
                               UInt32 inClientID, UInt32 inOperationID, UInt32 inIOBufferFrameSize,
                               const AudioServerPlugInIOCycleInfo *inIOCycleInfo)
{
    (void)inDriver; (void)inDeviceObjectID; (void)inClientID; (void)inOperationID;
    (void)inIOBufferFrameSize; (void)inIOCycleInfo;
    return 0;
}

/*
 * The one IO operation we do: provide input (microphone) samples. We drain
 * the shared ring into the client buffer, keeping a read cursor a little
 * behind the writer. Missing or stale data becomes silence (an underrun),
 * never a stall — see AGENTS.md.
 */
static OSStatus DoIOOperation(AudioServerPlugInDriverRef inDriver, AudioObjectID inDeviceObjectID,
                              AudioObjectID inStreamObjectID, UInt32 inClientID, UInt32 inOperationID,
                              UInt32 inIOBufferFrameSize, const AudioServerPlugInIOCycleInfo *inIOCycleInfo,
                              void *ioMainBuffer, void *ioSecondaryBuffer)
{
    (void)inDriver; (void)inDeviceObjectID; (void)inStreamObjectID; (void)inClientID;
    (void)inIOCycleInfo; (void)ioSecondaryBuffer;
    if (inOperationID != kAudioServerPlugInIOOperationReadInput || ioMainBuffer == NULL) {
        return 0;
    }
    float *out = (float *)ioMainBuffer;
    UInt32 frames = inIOBufferFrameSize;
    memset(out, 0, (size_t)frames * AUDIONET_CHANNELS * sizeof(float));

    const audionet_shm_t *shm = atomic_load_explicit(&gShm, memory_order_acquire);
#if AUDIONET_DRIVER_DEBUG
    {
        static UInt64 dn = 0;
        if (++dn % 100 == 0) {
            int ready = ShmReady(shm);
            double age = (shm && ready) ? (double)(mach_absolute_time() - shm->host_time) / gHostTicksPerSecond : -1.0;
            unsigned long long ww = (shm && ready) ? (unsigned long long)shm->write_frame : 0ULL;
            LOG("io: ready=%d age=%.3f w=%llu shm=%p", ready, age, ww, (const void *)shm);
        }
    }
#endif
    if (!ShmReady(shm)) {
        return 0; /* silence */
    }

    /* Freshness: if the writer has not written recently, stay silent and
     * force a resync so we start cleanly when it returns. */
    UInt64 nowHost = mach_absolute_time();
    UInt64 lastHost = shm->host_time;
    double ageSec = (nowHost > lastHost) ? (double)(nowHost - lastHost) / gHostTicksPerSecond : 0.0;
    if (ageSec > 0.25) {
        gNeedResync = 1;
        return 0;
    }

    UInt64 w = atomic_load_explicit((_Atomic uint64_t *)&shm->write_frame, memory_order_acquire);

    /* Advance the read cursor ONCE per IO cycle, not once per client. The host
     * calls this for every app capturing the device, all within one cycle
     * (same mIOCycleCounter); the window is chosen once and given to every
     * client, so the read rate stays steady no matter how many apps capture at
     * once. (A single cursor advanced on every call ran N times too fast with
     * N clients, overran the writer and resynced constantly -- the stutter.) */
    /* A cushion behind the writer that absorbs scheduling jitter when several
     * apps capture at once: big enough that a brief writer stall cannot let
     * the read cursor reach the write head (which glitches). ~40 ms, but at
     * least two IO buffers for tiny buffer sizes. */
    UInt64 lead = AUDIONET_SAMPLE_RATE / 25;
    if (lead < (UInt64)frames * 2) lead = (UInt64)frames * 2;
#if AUDIONET_DRIVER_DEBUG
    gDbgCalls++;
#endif
    UInt64 cycle = inIOCycleInfo ? inIOCycleInfo->mIOCycleCounter : gLastCycle;
    if (!gCycleValid || cycle != gLastCycle) {
        if (gNeedResync || gReadFrame + frames + lead < w || gReadFrame > w) {
            gReadFrame = (w > lead) ? (w - lead) : 0;
            gNeedResync = 0;
#if AUDIONET_DRIVER_DEBUG
            gDbgResyncs++;
#endif
        }
        gCycleStart = gReadFrame;
        gReadFrame += frames;
        gLastCycle = cycle;
        gCycleValid = 1;
#if AUDIONET_DRIVER_DEBUG
        gDbgAdvances++;
        gDbgFrames += frames;
        if (gDbgFrames >= AUDIONET_SAMPLE_RATE) {
            LOG("stress: DoIO-calls/s=%llu advances/s=%llu resyncs/s=%llu w=%llu cursor=%llu lead=%lld",
                (unsigned long long)gDbgCalls, (unsigned long long)gDbgAdvances,
                (unsigned long long)gDbgResyncs, (unsigned long long)w,
                (unsigned long long)gCycleStart, (long long)w - (long long)gCycleStart);
            gDbgFrames = 0; gDbgAdvances = 0; gDbgResyncs = 0; gDbgCalls = 0;
        }
#endif
    }

    for (UInt32 i = 0; i < frames; ++i) {
        UInt64 pos = gCycleStart + i;
        /* Only read positions the writer has produced and not yet overwritten. */
        if (pos < w && pos + AUDIONET_RING_FRAMES > w) {
            UInt64 slot = (pos % AUDIONET_RING_FRAMES) * AUDIONET_CHANNELS;
            out[i * AUDIONET_CHANNELS + 0] = shm->samples[slot + 0];
            out[i * AUDIONET_CHANNELS + 1] = shm->samples[slot + 1];
        }
        /* else: leave the silence memset wrote */
    }
    return 0;
}

/* ------------------------------------------------------------------ */
/* The driver interface and factory                                    */
/* ------------------------------------------------------------------ */

static AudioServerPlugInDriverInterface gInterface = {
    NULL,
    QueryInterface,
    AddRef,
    Release,
    Initialize,
    CreateDevice,
    DestroyDevice,
    AddDeviceClient,
    RemoveDeviceClient,
    PerformDeviceConfigurationChange,
    AbortDeviceConfigurationChange,
    HasProperty,
    IsPropertySettable,
    GetPropertyDataSize,
    GetPropertyData,
    SetPropertyData,
    StartIO,
    StopIO,
    GetZeroTimeStamp,
    WillDoIOOperation,
    BeginIOOperation,
    DoIOOperation,
    EndIOOperation,
};

static AudioServerPlugInDriverInterface *gInterfacePtr = &gInterface;
static AudioServerPlugInDriverRef gInstanceStorage = &gInterfacePtr;

/* CFPlugIn factory. Named in Info.plist's CFPlugInFactories. coreaudiod
 * finds it by name with dlsym, so it must be exported (the rest of the
 * bundle stays hidden, from -fvisibility=hidden). */
#define AUDIONET_EXPORT __attribute__((visibility("default")))
AUDIONET_EXPORT void *AudioNetDriver_Create(CFAllocatorRef inAllocator, CFUUIDRef inRequestedTypeUUID);
AUDIONET_EXPORT void *AudioNetDriver_Create(CFAllocatorRef inAllocator, CFUUIDRef inRequestedTypeUUID)
{
    (void)inAllocator;
    if (!CFEqual(inRequestedTypeUUID, kAudioServerPlugInTypeUUID)) {
        return NULL;
    }
    gInstance = gInstanceStorage;
    return gInstanceStorage;
}
