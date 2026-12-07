#import <AVFoundation/AVFoundation.h>
#import <AudioToolbox/AudioToolbox.h>
#import <CoreMedia/CoreMedia.h>
#import <Foundation/Foundation.h>
#import <dispatch/dispatch.h>
#import <os/lock.h>

#include <math.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

typedef struct MuzakSpatialRenderer MuzakSpatialRenderer;

enum {
    MUZAK_PUSH_OK = 0,
    MUZAK_PUSH_FULL = 1,
    MUZAK_PUSH_DRAINING = 2,
    MUZAK_PUSH_DEVICE_LOST = 3,
    MUZAK_PUSH_INVALID_INPUT = 4,
};

enum {
    MUZAK_STATE_PLAYING = 0,
    MUZAK_STATE_PAUSED = 1,
    MUZAK_STATE_DRAINING = 2,
    MUZAK_STATE_ENDED = 3,
    MUZAK_STATE_DEVICE_LOST = 4,
};

enum {
    MUZAK_MAX_CHANNELS = 8,
    MUZAK_MAX_SAMPLE_RATE = 768000,
    MUZAK_CHUNK_FRAMES = 1024,
    MUZAK_MIN_RING_FRAMES = 4096,
    MUZAK_END_TOLERANCE_FRAMES = 256,
};

static void *kMuzakStatusKVOContext = &kMuzakStatusKVOContext;

static inline uint64_t muzak_now_ns(void) {
    return clock_gettime_nsec_np(CLOCK_UPTIME_RAW);
}

static inline float muzak_clamp_volume(float v, float fallback) {
    if (!isfinite(v)) {
        return fallback;
    }
    if (v < 0.0f) {
        return 0.0f;
    }
    if (v > 1.0f) {
        return 1.0f;
    }
    return v;
}

static inline float muzak_sanitize_sample(float s) {
    return isfinite(s) ? s : 0.0f;
}

@interface MuzakSpatialImpl : NSObject {
@public
    os_unfair_lock _lock;

    uint32_t _sampleRate;
    uint16_t _channels;
    size_t _ringCapacityFrames;

    dispatch_queue_t _pumpQueue;
    CMAudioFormatDescriptionRef _formatDesc;
    AVSampleBufferAudioRenderer *_renderer;
    AVSampleBufferRenderSynchronizer *_synchronizer;
    id<NSObject> _flushObserver;

    float *_ringBuffer;
    size_t _ringReadFrame;
    size_t _ringWriteFrame;
    size_t _ringCountFrames;

    uint64_t _inFlightFrames;
    uint64_t _enqueuedAudioFrames;
    uint64_t _nextPtsFrame;
    uint64_t _timelineGapFrames;
    uint64_t _lastHeardFrames;
    uint64_t _preFlushTimelineFrame;
    uint64_t _accumulatedPlayNs;
    uint64_t _playResumedNs;
    uint64_t _generation;
    uint64_t _allowedSpatializationFormats;

    float _volume;
    BOOL _muted;
    BOOL _isPlaying;
    BOOL _clockStarted;
    BOOL _waitingForReset;
    BOOL _isEnding;
    BOOL _deviceLost;
    BOOL _destroyed;
    BOOL _pumpScheduled;
    BOOL _observingStatus;

    // Staging buffer accessed exclusively on _pumpQueue.
    float _staging[MUZAK_CHUNK_FRAMES * MUZAK_MAX_CHANNELS];
}

- (nullable instancetype)initWithSampleRate:(uint32_t)sampleRate
                                   channels:(uint16_t)channels
                                  deviceUID:(nullable const char *)deviceUID
                              initialVolume:(float)initialVolume
                               initialMuted:(BOOL)initialMuted;
- (void)destroy;
- (void)play;
- (void)pause;
- (void)flush;
- (void)finish;
- (int32_t)pushF32:(const float *)samples
       sampleCount:(size_t)sampleCount
 outWrittenSamples:(size_t *)outWrittenSamples;
- (void)setVolume:(float)volume;
- (void)setMuted:(BOOL)muted;
- (uint64_t)queuedFrames;
- (uint64_t)heardFrames;
- (int32_t)state;
- (uint64_t)allowedSpatializationFormats;

@end

@implementation MuzakSpatialImpl

- (nullable instancetype)initWithSampleRate:(uint32_t)sampleRate
                                   channels:(uint16_t)channels
                                  deviceUID:(nullable const char *)deviceUID
                              initialVolume:(float)initialVolume
                               initialMuted:(BOOL)initialMuted {
    if (sampleRate == 0 || sampleRate > MUZAK_MAX_SAMPLE_RATE || channels == 0 || channels > MUZAK_MAX_CHANNELS) {
        return nil;
    }

    self = [super init];
    if (self == nil) {
        return nil;
    }

    _lock = OS_UNFAIR_LOCK_INIT;
    _sampleRate = sampleRate;
    _channels = channels;

    size_t halfSecondFrames = (size_t)(sampleRate / 2u);
    _ringCapacityFrames = halfSecondFrames > MUZAK_MIN_RING_FRAMES ? halfSecondFrames : MUZAK_MIN_RING_FRAMES;

    _ringBuffer = (float *)calloc(_ringCapacityFrames * (size_t)channels, sizeof(float));
    if (_ringBuffer == NULL) {
        return nil;
    }

    NSString *deviceUIDString = nil;
    if (deviceUID != NULL && deviceUID[0] != '\0') {
        deviceUIDString = [NSString stringWithUTF8String:deviceUID];
        if (deviceUIDString == nil) {
            return nil;
        }
    }

    AudioStreamBasicDescription asbd;
    memset(&asbd, 0, sizeof(asbd));
    asbd.mSampleRate = (Float64)sampleRate;
    asbd.mFormatID = kAudioFormatLinearPCM;
    asbd.mFormatFlags = kLinearPCMFormatFlagIsFloat | kLinearPCMFormatFlagIsPacked;
    asbd.mBytesPerPacket = (UInt32)(4u * (uint32_t)channels);
    asbd.mFramesPerPacket = 1;
    asbd.mBytesPerFrame = (UInt32)(4u * (uint32_t)channels);
    asbd.mChannelsPerFrame = (UInt32)channels;
    asbd.mBitsPerChannel = 32;

    AudioChannelLayout layout;
    memset(&layout, 0, sizeof(layout));
    switch (channels) {
        case 1:
            layout.mChannelLayoutTag = kAudioChannelLayoutTag_Mono;
            break;
        case 2:
            layout.mChannelLayoutTag = kAudioChannelLayoutTag_Stereo;
            break;
        case 3:
            layout.mChannelLayoutTag = kAudioChannelLayoutTag_MPEG_3_0_A;
            break;
        case 4:
            layout.mChannelLayoutTag = kAudioChannelLayoutTag_Quadraphonic;
            break;
        case 5:
            layout.mChannelLayoutTag = kAudioChannelLayoutTag_MPEG_5_0_A;
            break;
        case 6:
            layout.mChannelLayoutTag = kAudioChannelLayoutTag_MPEG_5_1_A;
            break;
        case 7:
            layout.mChannelLayoutTag = kAudioChannelLayoutTag_MPEG_6_1_A;
            break;
        case 8:
            layout.mChannelLayoutTag = kAudioChannelLayoutTag_MPEG_7_1_C;
            break;
        default:
            layout.mChannelLayoutTag = kAudioChannelLayoutTag_DiscreteInOrder | (UInt32)channels;
            break;
    }
    size_t layoutSize = sizeof(AudioChannelLayout);
    const AudioChannelLayout *layoutPtr = &layout;

    OSStatus fmtStatus = CMAudioFormatDescriptionCreate(
        kCFAllocatorDefault,
        &asbd,
        layoutSize,
        layoutPtr,
        0,
        NULL,
        NULL,
        &_formatDesc);
    if (fmtStatus != noErr || _formatDesc == NULL) {
        return nil;
    }

    AVSampleBufferAudioRenderer *renderer = [[AVSampleBufferAudioRenderer alloc] init];
    AVSampleBufferRenderSynchronizer *synchronizer = [[AVSampleBufferRenderSynchronizer alloc] init];
    if (renderer == nil || synchronizer == nil) {
        return nil;
    }

    if (@available(macOS 11.3, *)) {
        synchronizer.delaysRateChangeUntilHasSufficientMediaData = NO;
    }
    if (@available(macOS 12.0, *)) {
        renderer.allowedAudioSpatializationFormats = AVAudioSpatializationFormatMonoStereoAndMultichannel;
        _allowedSpatializationFormats = (uint64_t)renderer.allowedAudioSpatializationFormats;
    }

    if (deviceUIDString != nil) {
        renderer.audioOutputDeviceUniqueID = deviceUIDString;
    }

    float clampedVolume = muzak_clamp_volume(initialVolume, 1.0f);
    _volume = clampedVolume;
    _muted = initialMuted;
    renderer.volume = clampedVolume;
    renderer.muted = initialMuted;

    [synchronizer addRenderer:renderer];

    dispatch_queue_attr_t baseAttr = dispatch_queue_attr_make_with_autorelease_frequency(
        DISPATCH_QUEUE_SERIAL,
        DISPATCH_AUTORELEASE_FREQUENCY_WORK_ITEM);
    dispatch_queue_attr_t queueAttr = dispatch_queue_attr_make_with_qos_class(
        baseAttr,
        QOS_CLASS_USER_INTERACTIVE,
        0);
    dispatch_queue_t pumpQueue = dispatch_queue_create("com.muzak.spatial.macos.pump", queueAttr);
    if (pumpQueue == nil) {
        [synchronizer removeRenderer:renderer atTime:kCMTimeInvalid completionHandler:nil];
        return nil;
    }

    _renderer = renderer;
    _synchronizer = synchronizer;
    _pumpQueue = pumpQueue;

    [renderer addObserver:self
               forKeyPath:@"status"
                  options:NSKeyValueObservingOptionNew
                  context:kMuzakStatusKVOContext];
    _observingStatus = YES;
    if (renderer.status == AVQueuedSampleBufferRenderingStatusFailed) {
        _deviceLost = YES;
    }

    __weak MuzakSpatialImpl *weakSelf = self;
    [renderer requestMediaDataWhenReadyOnQueue:pumpQueue usingBlock:^{
        MuzakSpatialImpl *strongSelf = weakSelf;
        if (strongSelf != nil) {
            [strongSelf pumpOnQueue];
        }
    }];

    _flushObserver = [[NSNotificationCenter defaultCenter]
        addObserverForName:AVSampleBufferAudioRendererWasFlushedAutomaticallyNotification
                    object:renderer
                     queue:nil
                usingBlock:^(NSNotification * _Nonnull note) {
                    (void)note;
                    MuzakSpatialImpl *strongSelf = weakSelf;
                    if (strongSelf != nil) {
                        [strongSelf handleAutomaticFlush];
                    }
                }];

    return self;
}

- (void)dealloc {
    if (_observingStatus && _renderer != nil) {
        [_renderer removeObserver:self forKeyPath:@"status" context:kMuzakStatusKVOContext];
        _observingStatus = NO;
    }
    if (_flushObserver != nil) {
        [[NSNotificationCenter defaultCenter] removeObserver:_flushObserver];
        _flushObserver = nil;
    }
    if (_formatDesc != NULL) {
        CFRelease(_formatDesc);
        _formatDesc = NULL;
    }
    if (_ringBuffer != NULL) {
        free(_ringBuffer);
        _ringBuffer = NULL;
    }
}

- (void)observeValueForKeyPath:(NSString *)keyPath
                      ofObject:(id)object
                        change:(NSDictionary<NSKeyValueChangeKey, id> *)change
                       context:(void *)context {
    if (context != kMuzakStatusKVOContext) {
        [super observeValueForKeyPath:keyPath ofObject:object change:change context:context];
        return;
    }
    NSNumber *newStatus = change[NSKeyValueChangeNewKey];
    if ([newStatus isKindOfClass:[NSNumber class]] &&
        (AVQueuedSampleBufferRenderingStatus)newStatus.integerValue == AVQueuedSampleBufferRenderingStatusFailed) {
        os_unfair_lock_lock(&_lock);
        _deviceLost = YES;
        os_unfair_lock_unlock(&_lock);
    }
}

- (void)handleAutomaticFlush {
    os_unfair_lock_lock(&_lock);
    _deviceLost = YES;
    os_unfair_lock_unlock(&_lock);
}

// Caller must hold _lock. `ct` must have been read from _synchronizer outside _lock.
- (uint64_t)computeTimelineFrameLockedWithCurrentTime:(CMTime)ct nowNs:(uint64_t)nowNs {
    if (!_clockStarted) {
        return 0;
    }
    if (!CMTIME_IS_NUMERIC(ct)) {
        return 0;
    }
    CMTime scaled = CMTimeConvertScale(ct, (int32_t)_sampleRate, kCMTimeRoundingMethod_Default);
    if (!CMTIME_IS_NUMERIC(scaled)) {
        return 0;
    }
    if (scaled.value <= 0) {
        if (_waitingForReset) {
            _waitingForReset = NO;
            _preFlushTimelineFrame = 0;
        }
        return 0;
    }
    uint64_t rawFrame = (uint64_t)scaled.value;
    if (_waitingForReset) {
        uint64_t activeNs = 0;
        if (_isPlaying && _playResumedNs > 0 && nowNs > _playResumedNs) {
            activeNs = nowNs - _playResumedNs;
        }
        uint64_t maxElapsedNs = _accumulatedPlayNs + activeNs;
        uint64_t elapsedFrames = (uint64_t)(((__uint128_t)maxElapsedNs * (__uint128_t)_sampleRate) / 1000000000ULL);
        uint64_t slackFrames = (uint64_t)_sampleRate / 10ULL;
        uint64_t upperBoundFrames = elapsedFrames + slackFrames;
        if (rawFrame > upperBoundFrames) {
            return 0;
        }
        if (_preFlushTimelineFrame > 0 &&
            rawFrame >= _preFlushTimelineFrame &&
            elapsedFrames < _preFlushTimelineFrame) {
            return 0;
        }
        _waitingForReset = NO;
        _preFlushTimelineFrame = 0;
    }
    return rawFrame;
}

// Runs exclusively on _pumpQueue.
- (void)pumpOnQueue {
    @autoreleasepool {
        AVSampleBufferAudioRenderer *renderer = nil;
        AVSampleBufferRenderSynchronizer *synchronizer = nil;
        CMAudioFormatDescriptionRef formatDesc = NULL;

        os_unfair_lock_lock(&_lock);
        _pumpScheduled = NO;
        if (_destroyed || _deviceLost) {
            os_unfair_lock_unlock(&_lock);
            return;
        }
        renderer = _renderer;
        synchronizer = _synchronizer;
        formatDesc = _formatDesc;
        os_unfair_lock_unlock(&_lock);

        if (renderer == nil || synchronizer == nil || formatDesc == NULL) {
            return;
        }

        if (renderer.status == AVQueuedSampleBufferRenderingStatusFailed) {
            os_unfair_lock_lock(&_lock);
            _deviceLost = YES;
            os_unfair_lock_unlock(&_lock);
            return;
        }

        while (renderer.isReadyForMoreMediaData) {
            size_t chunkFrames = 0;
            BOOL clockStarted = NO;
            uint64_t nextPtsFrame = 0;
            uint64_t timelineGapFrames = 0;
            uint64_t gen = 0;

            os_unfair_lock_lock(&_lock);
            if (_destroyed || _deviceLost || _ringCountFrames == 0 || _ringBuffer == NULL) {
                os_unfair_lock_unlock(&_lock);
                break;
            }
            chunkFrames = _ringCountFrames < MUZAK_CHUNK_FRAMES ? _ringCountFrames : MUZAK_CHUNK_FRAMES;
            size_t ch = (size_t)_channels;
            size_t firstFrames = _ringCapacityFrames - _ringReadFrame;
            if (firstFrames > chunkFrames) {
                firstFrames = chunkFrames;
            }
            size_t secondFrames = chunkFrames - firstFrames;
            memcpy(_staging,
                   _ringBuffer + (_ringReadFrame * ch),
                   firstFrames * ch * sizeof(float));
            if (secondFrames > 0) {
                memcpy(_staging + (firstFrames * ch),
                       _ringBuffer,
                       secondFrames * ch * sizeof(float));
            }
            _ringReadFrame = (_ringReadFrame + chunkFrames) % _ringCapacityFrames;
            _ringCountFrames -= chunkFrames;
            _inFlightFrames += (uint64_t)chunkFrames;

            clockStarted = _clockStarted;
            nextPtsFrame = _nextPtsFrame;
            timelineGapFrames = _timelineGapFrames;
            gen = _generation;
            os_unfair_lock_unlock(&_lock);

            uint64_t ptsFrame = nextPtsFrame;
            if (clockStarted) {
                CMTime ct = [synchronizer currentTime];
                uint64_t nowNs = muzak_now_ns();
                uint64_t currentTimelineFrame = 0;

                os_unfair_lock_lock(&_lock);
                if (!_destroyed && _generation == gen) {
                    currentTimelineFrame = [self computeTimelineFrameLockedWithCurrentTime:ct nowNs:nowNs];
                }
                os_unfair_lock_unlock(&_lock);

                if (currentTimelineFrame > ptsFrame) {
                    uint64_t cushionFrames = (uint64_t)(_sampleRate / 100u);
                    if (cushionFrames == 0) {
                        cushionFrames = 1;
                    }
                    uint64_t targetPts = currentTimelineFrame + cushionFrames;
                    timelineGapFrames += (targetPts - ptsFrame);
                    ptsFrame = targetPts;
                }
            }

            size_t byteCount = chunkFrames * (size_t)_channels * sizeof(float);
            CMBlockBufferRef blockBuffer = NULL;
            OSStatus status = CMBlockBufferCreateWithMemoryBlock(
                kCFAllocatorDefault,
                NULL,
                byteCount,
                kCFAllocatorDefault,
                NULL,
                0,
                byteCount,
                0,
                &blockBuffer);
            if (status != kCMBlockBufferNoErr || blockBuffer == NULL) {
                if (blockBuffer != NULL) {
                    CFRelease(blockBuffer);
                }
                os_unfair_lock_lock(&_lock);
                _inFlightFrames -= (uint64_t)chunkFrames;
                _deviceLost = YES;
                os_unfair_lock_unlock(&_lock);
                break;
            }

            status = CMBlockBufferReplaceDataBytes(_staging, blockBuffer, 0, byteCount);
            if (status != kCMBlockBufferNoErr) {
                CFRelease(blockBuffer);
                os_unfair_lock_lock(&_lock);
                _inFlightFrames -= (uint64_t)chunkFrames;
                _deviceLost = YES;
                os_unfair_lock_unlock(&_lock);
                break;
            }

            CMSampleBufferRef sampleBuffer = NULL;
            CMTime pts = CMTimeMake((int64_t)ptsFrame, (int32_t)_sampleRate);
            status = CMAudioSampleBufferCreateReadyWithPacketDescriptions(
                kCFAllocatorDefault,
                blockBuffer,
                formatDesc,
                (CMItemCount)chunkFrames,
                pts,
                NULL,
                &sampleBuffer);
            CFRelease(blockBuffer);
            if (status != noErr || sampleBuffer == NULL) {
                if (sampleBuffer != NULL) {
                    CFRelease(sampleBuffer);
                }
                os_unfair_lock_lock(&_lock);
                _inFlightFrames -= (uint64_t)chunkFrames;
                _deviceLost = YES;
                os_unfair_lock_unlock(&_lock);
                break;
            }

            [renderer enqueueSampleBuffer:sampleBuffer];
            CFRelease(sampleBuffer);

            BOOL failed = (renderer.status == AVQueuedSampleBufferRenderingStatusFailed);
            os_unfair_lock_lock(&_lock);
            _inFlightFrames -= (uint64_t)chunkFrames;
            if (failed) {
                _deviceLost = YES;
            } else if (!_destroyed && _generation == gen) {
                _enqueuedAudioFrames += (uint64_t)chunkFrames;
                _nextPtsFrame = ptsFrame + (uint64_t)chunkFrames;
                _timelineGapFrames = timelineGapFrames;
            }
            os_unfair_lock_unlock(&_lock);

            if (failed) {
                break;
            }
        }

        os_unfair_lock_lock(&_lock);
        BOOL shouldStartClock = (!_destroyed && !_deviceLost && _isPlaying && !_clockStarted && _enqueuedAudioFrames > 0);
        os_unfair_lock_unlock(&_lock);

        if (shouldStartClock) {
            [synchronizer setRate:1.0 time:kCMTimeZero];
            uint64_t nowNs = muzak_now_ns();
            os_unfair_lock_lock(&_lock);
            if (!_destroyed && !_deviceLost && _isPlaying && !_clockStarted) {
                _clockStarted = YES;
                _playResumedNs = nowNs;
            }
            os_unfair_lock_unlock(&_lock);
        }
    }
}

// Runs exclusively on _pumpQueue from destroy.
- (void)teardownOnQueue {
    @autoreleasepool {
        AVSampleBufferAudioRenderer *renderer = _renderer;
        AVSampleBufferRenderSynchronizer *synchronizer = _synchronizer;

        if (renderer != nil) {
            [renderer stopRequestingMediaData];
        }
        if (synchronizer != nil) {
            [synchronizer setRate:0.0];
        }
        if (renderer != nil) {
            [renderer flush];
        }
        if (synchronizer != nil && renderer != nil) {
            [synchronizer removeRenderer:renderer atTime:kCMTimeInvalid completionHandler:nil];
        }
        if (_observingStatus && renderer != nil) {
            [renderer removeObserver:self forKeyPath:@"status" context:kMuzakStatusKVOContext];
            _observingStatus = NO;
        }

        CMAudioFormatDescriptionRef formatDesc = NULL;
        float *ringBuffer = NULL;

        os_unfair_lock_lock(&_lock);
        _renderer = nil;
        _synchronizer = nil;
        formatDesc = _formatDesc;
        _formatDesc = NULL;
        ringBuffer = _ringBuffer;
        _ringBuffer = NULL;
        _ringReadFrame = 0;
        _ringWriteFrame = 0;
        _ringCountFrames = 0;
        _inFlightFrames = 0;
        os_unfair_lock_unlock(&_lock);

        if (formatDesc != NULL) {
            CFRelease(formatDesc);
        }
        if (ringBuffer != NULL) {
            free(ringBuffer);
        }
    }
}

- (void)destroy {
    id<NSObject> observer = nil;
    os_unfair_lock_lock(&_lock);
    if (_destroyed) {
        os_unfair_lock_unlock(&_lock);
        return;
    }
    _destroyed = YES;
    observer = _flushObserver;
    _flushObserver = nil;
    os_unfair_lock_unlock(&_lock);

    if (observer != nil) {
        [[NSNotificationCenter defaultCenter] removeObserver:observer];
    }

    if (_pumpQueue != nil) {
        dispatch_sync(_pumpQueue, ^{
            [self teardownOnQueue];
        });
    }
}

- (void)play {
    os_unfair_lock_lock(&_lock);
    BOOL destroyed = _destroyed;
    os_unfair_lock_unlock(&_lock);
    if (destroyed) {
        return;
    }

    dispatch_sync(_pumpQueue, ^{
        @autoreleasepool {
            os_unfair_lock_lock(&self->_lock);
            if (self->_destroyed || self->_deviceLost) {
                os_unfair_lock_unlock(&self->_lock);
                return;
            }
            self->_isPlaying = YES;
            BOOL clockStarted = self->_clockStarted;
            uint64_t enqueuedAudioFrames = self->_enqueuedAudioFrames;
            AVSampleBufferRenderSynchronizer *synchronizer = self->_synchronizer;
            os_unfair_lock_unlock(&self->_lock);

            if (synchronizer != nil) {
                if (clockStarted) {
                    [synchronizer setRate:1.0];
                    uint64_t nowNs = muzak_now_ns();
                    os_unfair_lock_lock(&self->_lock);
                    if (!self->_destroyed && self->_isPlaying && self->_playResumedNs == 0) {
                        self->_playResumedNs = nowNs;
                    }
                    os_unfair_lock_unlock(&self->_lock);
                } else if (enqueuedAudioFrames > 0) {
                    [synchronizer setRate:1.0 time:kCMTimeZero];
                    uint64_t nowNs = muzak_now_ns();
                    os_unfair_lock_lock(&self->_lock);
                    if (!self->_destroyed && self->_isPlaying && !self->_clockStarted) {
                        self->_clockStarted = YES;
                        self->_playResumedNs = nowNs;
                    }
                    os_unfair_lock_unlock(&self->_lock);
                }
            }

            [self pumpOnQueue];
        }
    });
}

- (void)pause {
    os_unfair_lock_lock(&_lock);
    BOOL destroyed = _destroyed;
    os_unfair_lock_unlock(&_lock);
    if (destroyed) {
        return;
    }

    dispatch_sync(_pumpQueue, ^{
        @autoreleasepool {
            os_unfair_lock_lock(&self->_lock);
            if (self->_destroyed) {
                os_unfair_lock_unlock(&self->_lock);
                return;
            }
            AVSampleBufferRenderSynchronizer *synchronizer = self->_synchronizer;
            os_unfair_lock_unlock(&self->_lock);

            if (synchronizer != nil) {
                [synchronizer setRate:0.0];
            }

            (void)[self heardFrames];

            uint64_t nowNs = muzak_now_ns();
            os_unfair_lock_lock(&self->_lock);
            if (self->_destroyed) {
                os_unfair_lock_unlock(&self->_lock);
                return;
            }
            if (self->_isPlaying && self->_clockStarted && self->_playResumedNs > 0) {
                if (nowNs > self->_playResumedNs) {
                    self->_accumulatedPlayNs += (nowNs - self->_playResumedNs);
                }
                self->_playResumedNs = 0;
            }
            self->_isPlaying = NO;
            os_unfair_lock_unlock(&self->_lock);
        }
    });
}

- (void)flush {
    os_unfair_lock_lock(&_lock);
    BOOL destroyed = _destroyed;
    os_unfair_lock_unlock(&_lock);
    if (destroyed) {
        return;
    }

    dispatch_sync(_pumpQueue, ^{
        @autoreleasepool {
            os_unfair_lock_lock(&self->_lock);
            if (self->_destroyed) {
                os_unfair_lock_unlock(&self->_lock);
                return;
            }
            AVSampleBufferRenderSynchronizer *synchronizer = self->_synchronizer;
            AVSampleBufferAudioRenderer *renderer = self->_renderer;
            os_unfair_lock_unlock(&self->_lock);

            uint64_t preFlushFrame = 0;
            if (synchronizer != nil) {
                CMTime preCt = [synchronizer currentTime];
                if (CMTIME_IS_NUMERIC(preCt)) {
                    CMTime scaled = CMTimeConvertScale(
                        preCt,
                        (int32_t)self->_sampleRate,
                        kCMTimeRoundingMethod_Default);
                    if (CMTIME_IS_NUMERIC(scaled) && scaled.value > 0) {
                        preFlushFrame = (uint64_t)scaled.value;
                    }
                }
            }

            os_unfair_lock_lock(&self->_lock);
            if (self->_destroyed) {
                os_unfair_lock_unlock(&self->_lock);
                return;
            }
            self->_ringReadFrame = 0;
            self->_ringWriteFrame = 0;
            self->_ringCountFrames = 0;
            self->_inFlightFrames = 0;
            self->_enqueuedAudioFrames = 0;
            self->_nextPtsFrame = 0;
            self->_timelineGapFrames = 0;
            self->_lastHeardFrames = 0;
            self->_preFlushTimelineFrame = preFlushFrame;
            self->_clockStarted = NO;
            self->_isEnding = NO;
            self->_waitingForReset = YES;
            self->_accumulatedPlayNs = 0;
            self->_playResumedNs = 0;
            self->_generation += 1;
            // Preserve _isPlaying so recovery and progressive handoff callers auto-resume on new audio.
            os_unfair_lock_unlock(&self->_lock);

            if (synchronizer != nil) {
                [synchronizer setRate:0.0 time:kCMTimeZero];
            }
            if (renderer != nil) {
                [renderer flush];
            }
        }
    });
}

- (void)finish {
    BOOL shouldSchedule = NO;
    os_unfair_lock_lock(&_lock);
    if (_destroyed) {
        os_unfair_lock_unlock(&_lock);
        return;
    }
    _isEnding = YES;
    if (!_pumpScheduled && _ringCountFrames > 0) {
        _pumpScheduled = YES;
        shouldSchedule = YES;
    }
    os_unfair_lock_unlock(&_lock);

    if (shouldSchedule) {
        dispatch_async(_pumpQueue, ^{
            [self pumpOnQueue];
        });
    }
}

- (int32_t)pushF32:(const float *)samples
       sampleCount:(size_t)sampleCount
 outWrittenSamples:(size_t *)outWrittenSamples {
    if (outWrittenSamples != NULL) {
        *outWrittenSamples = 0;
    }
    if (sampleCount == 0) {
        return MUZAK_PUSH_OK;
    }
    if (samples == NULL || (sampleCount % (size_t)_channels) != 0) {
        return MUZAK_PUSH_INVALID_INPUT;
    }

    size_t requestedFrames = sampleCount / (size_t)_channels;
    size_t framesToCopy = 0;
    BOOL shouldSchedule = NO;
    int32_t result = MUZAK_PUSH_OK;

    os_unfair_lock_lock(&_lock);
    if (_destroyed || _deviceLost || _renderer == nil || _ringBuffer == NULL) {
        result = MUZAK_PUSH_DEVICE_LOST;
    } else if (_isEnding) {
        result = MUZAK_PUSH_DRAINING;
    } else {
        size_t freeFrames = _ringCapacityFrames - _ringCountFrames;
        if (freeFrames == 0) {
            result = MUZAK_PUSH_FULL;
            if (!_pumpScheduled) {
                _pumpScheduled = YES;
                shouldSchedule = YES;
            }
        } else {
            framesToCopy = requestedFrames < freeFrames ? requestedFrames : freeFrames;
            size_t ch = (size_t)_channels;
            size_t writeFrame = _ringWriteFrame;
            for (size_t f = 0; f < framesToCopy; ++f) {
                const float *src = samples + (f * ch);
                float *dst = _ringBuffer + (writeFrame * ch);
                for (size_t c = 0; c < ch; ++c) {
                    dst[c] = muzak_sanitize_sample(src[c]);
                }
                writeFrame += 1;
                if (writeFrame == _ringCapacityFrames) {
                    writeFrame = 0;
                }
            }
            _ringWriteFrame = writeFrame;
            _ringCountFrames += framesToCopy;
            if (!_pumpScheduled) {
                _pumpScheduled = YES;
                shouldSchedule = YES;
            }
            result = MUZAK_PUSH_OK;
        }
    }
    os_unfair_lock_unlock(&_lock);

    if (outWrittenSamples != NULL) {
        *outWrittenSamples = framesToCopy * (size_t)_channels;
    }
    if (shouldSchedule) {
        dispatch_async(_pumpQueue, ^{
            [self pumpOnQueue];
        });
    }
    return result;
}

- (void)setVolume:(float)volume {
    if (!isfinite(volume)) {
        return;
    }
    float clamped = muzak_clamp_volume(volume, 1.0f);
    os_unfair_lock_lock(&_lock);
    if (_destroyed) {
        os_unfair_lock_unlock(&_lock);
        return;
    }
    _volume = clamped;
    os_unfair_lock_unlock(&_lock);

    dispatch_async(_pumpQueue, ^{
        @autoreleasepool {
            os_unfair_lock_lock(&self->_lock);
            if (self->_destroyed) {
                os_unfair_lock_unlock(&self->_lock);
                return;
            }
            float latestVolume = self->_volume;
            AVSampleBufferAudioRenderer *renderer = self->_renderer;
            os_unfair_lock_unlock(&self->_lock);

            if (renderer != nil) {
                renderer.volume = latestVolume;
            }
        }
    });
}

- (void)setMuted:(BOOL)muted {
    os_unfair_lock_lock(&_lock);
    if (_destroyed) {
        os_unfair_lock_unlock(&_lock);
        return;
    }
    _muted = muted;
    os_unfair_lock_unlock(&_lock);

    dispatch_async(_pumpQueue, ^{
        @autoreleasepool {
            os_unfair_lock_lock(&self->_lock);
            if (self->_destroyed) {
                os_unfair_lock_unlock(&self->_lock);
                return;
            }
            BOOL latestMuted = self->_muted;
            AVSampleBufferAudioRenderer *renderer = self->_renderer;
            os_unfair_lock_unlock(&self->_lock);

            if (renderer != nil) {
                renderer.muted = latestMuted;
            }
        }
    });
}

- (uint64_t)heardFrames {
    AVSampleBufferRenderSynchronizer *synchronizer = nil;
    uint64_t gen = 0;

    os_unfair_lock_lock(&_lock);
    if (_destroyed || !_isPlaying || !_clockStarted) {
        uint64_t last = _lastHeardFrames;
        os_unfair_lock_unlock(&_lock);
        return last;
    }
    synchronizer = _synchronizer;
    gen = _generation;
    os_unfair_lock_unlock(&_lock);

    CMTime ct = synchronizer != nil ? [synchronizer currentTime] : kCMTimeInvalid;
    uint64_t nowNs = muzak_now_ns();

    os_unfair_lock_lock(&_lock);
    if (!_destroyed && _isPlaying && _clockStarted && _generation == gen) {
        uint64_t timelineFrame = [self computeTimelineFrameLockedWithCurrentTime:ct nowNs:nowNs];
        uint64_t rawHeard = (timelineFrame > _timelineGapFrames)
            ? (timelineFrame - _timelineGapFrames)
            : 0;
        if (rawHeard > _enqueuedAudioFrames) {
            rawHeard = _enqueuedAudioFrames;
        }
        if (rawHeard > _lastHeardFrames) {
            _lastHeardFrames = rawHeard;
        }
    }
    uint64_t result = _lastHeardFrames;
    os_unfair_lock_unlock(&_lock);
    return result;
}

- (uint64_t)queuedFrames {
    AVSampleBufferRenderSynchronizer *synchronizer = nil;
    uint64_t gen = 0;

    os_unfair_lock_lock(&_lock);
    if (_destroyed) {
        os_unfair_lock_unlock(&_lock);
        return 0;
    }
    if (!_isPlaying || !_clockStarted) {
        uint64_t inRenderer = (_enqueuedAudioFrames > _lastHeardFrames)
            ? (_enqueuedAudioFrames - _lastHeardFrames)
            : 0;
        uint64_t total = (uint64_t)_ringCountFrames + _inFlightFrames + inRenderer;
        os_unfair_lock_unlock(&_lock);
        return total;
    }
    synchronizer = _synchronizer;
    gen = _generation;
    os_unfair_lock_unlock(&_lock);

    CMTime ct = synchronizer != nil ? [synchronizer currentTime] : kCMTimeInvalid;
    uint64_t nowNs = muzak_now_ns();

    os_unfair_lock_lock(&_lock);
    if (_destroyed) {
        os_unfair_lock_unlock(&_lock);
        return 0;
    }
    if (_isPlaying && _clockStarted && _generation == gen) {
        uint64_t timelineFrame = [self computeTimelineFrameLockedWithCurrentTime:ct nowNs:nowNs];
        uint64_t rawHeard = (timelineFrame > _timelineGapFrames)
            ? (timelineFrame - _timelineGapFrames)
            : 0;
        if (rawHeard > _enqueuedAudioFrames) {
            rawHeard = _enqueuedAudioFrames;
        }
        if (rawHeard > _lastHeardFrames) {
            _lastHeardFrames = rawHeard;
        }
    }
    uint64_t inRenderer = (_enqueuedAudioFrames > _lastHeardFrames)
        ? (_enqueuedAudioFrames - _lastHeardFrames)
        : 0;
    uint64_t total = (uint64_t)_ringCountFrames + _inFlightFrames + inRenderer;
    os_unfair_lock_unlock(&_lock);
    return total;
}

- (int32_t)state {
    AVSampleBufferRenderSynchronizer *synchronizer = nil;
    uint64_t gen = 0;

    os_unfair_lock_lock(&_lock);
    if (_destroyed || _deviceLost || _renderer == nil || _synchronizer == nil) {
        os_unfair_lock_unlock(&_lock);
        return MUZAK_STATE_DEVICE_LOST;
    }
    if (!_isPlaying) {
        os_unfair_lock_unlock(&_lock);
        return MUZAK_STATE_PAUSED;
    }
    if (!_isEnding) {
        os_unfair_lock_unlock(&_lock);
        return MUZAK_STATE_PLAYING;
    }
    if (_ringCountFrames > 0 || _inFlightFrames > 0) {
        os_unfair_lock_unlock(&_lock);
        return MUZAK_STATE_DRAINING;
    }
    if (_enqueuedAudioFrames == 0) {
        os_unfair_lock_unlock(&_lock);
        return MUZAK_STATE_ENDED;
    }
    if (!_clockStarted) {
        os_unfair_lock_unlock(&_lock);
        return MUZAK_STATE_DRAINING;
    }
    synchronizer = _synchronizer;
    gen = _generation;
    os_unfair_lock_unlock(&_lock);

    CMTime ct = [synchronizer currentTime];
    uint64_t nowNs = muzak_now_ns();

    os_unfair_lock_lock(&_lock);
    if (_destroyed || _deviceLost) {
        os_unfair_lock_unlock(&_lock);
        return MUZAK_STATE_DEVICE_LOST;
    }
    if (!_isPlaying) {
        os_unfair_lock_unlock(&_lock);
        return MUZAK_STATE_PAUSED;
    }
    if (_isEnding) {
        if (_ringCountFrames == 0 && _inFlightFrames == 0) {
            if (_enqueuedAudioFrames == 0) {
                os_unfair_lock_unlock(&_lock);
                return MUZAK_STATE_ENDED;
            }
            if (_clockStarted && _generation == gen) {
                uint64_t currentTimelineFrame = [self computeTimelineFrameLockedWithCurrentTime:ct nowNs:nowNs];
                uint64_t endThreshold = (_nextPtsFrame > MUZAK_END_TOLERANCE_FRAMES)
                    ? (_nextPtsFrame - MUZAK_END_TOLERANCE_FRAMES)
                    : _nextPtsFrame;
                if (currentTimelineFrame >= endThreshold) {
                    os_unfair_lock_unlock(&_lock);
                    return MUZAK_STATE_ENDED;
                }
            }
        }
        os_unfair_lock_unlock(&_lock);
        return MUZAK_STATE_DRAINING;
    }
    os_unfair_lock_unlock(&_lock);
    return MUZAK_STATE_PLAYING;
}

- (uint64_t)allowedSpatializationFormats {
    os_unfair_lock_lock(&_lock);
    uint64_t formats = _destroyed ? 0 : _allowedSpatializationFormats;
    os_unfair_lock_unlock(&_lock);
    return formats;
}

@end

MuzakSpatialRenderer *muzak_spatial_create(
    uint32_t sample_rate,
    uint16_t channels,
    const char *device_uid_nullable,
    float initial_volume,
    bool initial_muted) {
    @autoreleasepool {
        MuzakSpatialImpl *impl = [[MuzakSpatialImpl alloc]
            initWithSampleRate:sample_rate
                      channels:channels
                     deviceUID:device_uid_nullable
                 initialVolume:initial_volume
                  initialMuted:initial_muted ? YES : NO];
        if (impl == nil) {
            return NULL;
        }
        return (MuzakSpatialRenderer *)CFBridgingRetain(impl);
    }
}

void muzak_spatial_destroy(MuzakSpatialRenderer *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakSpatialImpl *impl = (__bridge_transfer MuzakSpatialImpl *)handle;
        [impl destroy];
    }
}

void muzak_spatial_play(MuzakSpatialRenderer *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakSpatialImpl *impl = (__bridge MuzakSpatialImpl *)handle;
        [impl play];
    }
}

void muzak_spatial_pause(MuzakSpatialRenderer *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakSpatialImpl *impl = (__bridge MuzakSpatialImpl *)handle;
        [impl pause];
    }
}

void muzak_spatial_flush(MuzakSpatialRenderer *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakSpatialImpl *impl = (__bridge MuzakSpatialImpl *)handle;
        [impl flush];
    }
}

void muzak_spatial_finish(MuzakSpatialRenderer *handle) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakSpatialImpl *impl = (__bridge MuzakSpatialImpl *)handle;
        [impl finish];
    }
}

int32_t muzak_spatial_push_f32(
    MuzakSpatialRenderer *handle,
    const float *samples,
    size_t sample_count,
    size_t *out_written_samples) {
    if (out_written_samples != NULL) {
        *out_written_samples = 0;
    }
    if (handle == NULL) {
        return MUZAK_PUSH_INVALID_INPUT;
    }
    @autoreleasepool {
        MuzakSpatialImpl *impl = (__bridge MuzakSpatialImpl *)handle;
        return [impl pushF32:samples sampleCount:sample_count outWrittenSamples:out_written_samples];
    }
}

void muzak_spatial_set_volume(MuzakSpatialRenderer *handle, float volume) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakSpatialImpl *impl = (__bridge MuzakSpatialImpl *)handle;
        [impl setVolume:volume];
    }
}

void muzak_spatial_set_muted(MuzakSpatialRenderer *handle, bool muted) {
    if (handle == NULL) {
        return;
    }
    @autoreleasepool {
        MuzakSpatialImpl *impl = (__bridge MuzakSpatialImpl *)handle;
        [impl setMuted:muted ? YES : NO];
    }
}

uint64_t muzak_spatial_queued_frames(MuzakSpatialRenderer *handle) {
    if (handle == NULL) {
        return 0;
    }
    @autoreleasepool {
        MuzakSpatialImpl *impl = (__bridge MuzakSpatialImpl *)handle;
        return [impl queuedFrames];
    }
}

uint64_t muzak_spatial_heard_frames(MuzakSpatialRenderer *handle) {
    if (handle == NULL) {
        return 0;
    }
    @autoreleasepool {
        MuzakSpatialImpl *impl = (__bridge MuzakSpatialImpl *)handle;
        return [impl heardFrames];
    }
}

int32_t muzak_spatial_state(MuzakSpatialRenderer *handle) {
    if (handle == NULL) {
        return MUZAK_STATE_DEVICE_LOST;
    }
    @autoreleasepool {
        MuzakSpatialImpl *impl = (__bridge MuzakSpatialImpl *)handle;
        return [impl state];
    }
}

uint64_t muzak_spatial_allowed_spatialization_formats(const MuzakSpatialRenderer *handle) {
    if (handle == NULL) {
        return 0;
    }
    @autoreleasepool {
        MuzakSpatialImpl *impl = (__bridge MuzakSpatialImpl *)(const void *)handle;
        return [impl allowedSpatializationFormats];
    }
}
