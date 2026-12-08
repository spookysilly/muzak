#import <AVFAudio/AVFAudio.h>
#import <Foundation/Foundation.h>
#import <dispatch/dispatch.h>
#import <os/lock.h>

#include <pthread.h>
#include <stdbool.h>
#include <stdint.h>

enum {
    MUZAK_ARB_COMPLETED_UNCHANGED = 0,
    MUZAK_ARB_COMPLETED_CHANGED = 1,
    MUZAK_ARB_FAILED = 2,
    MUZAK_ARB_TIMED_OUT = 3,
    MUZAK_ARB_UNSUPPORTED = 4,
};

static const uint64_t MUZAK_ARB_MAX_TIMEOUT_MS = 30000ULL;

@interface MuzakArbitrationState : NSObject {
@public
    os_unfair_lock _lock;
    dispatch_semaphore_t _sem;
    int32_t _status;
    BOOL _completed;
}
@end

@implementation MuzakArbitrationState

- (nullable instancetype)init {
    self = [super init];
    if (self == nil) {
        return nil;
    }
    _lock = OS_UNFAIR_LOCK_INIT;
    _sem = dispatch_semaphore_create(0);
    if (_sem == nil) {
        return nil;
    }
    _status = MUZAK_ARB_TIMED_OUT;
    _completed = NO;
    return self;
}

@end

int32_t muzak_routing_arbiter_begin_playback(uint64_t timeout_ms) {
    @autoreleasepool {
        if (@available(macOS 11.0, *)) {
            if (pthread_main_np() != 0) {
                return MUZAK_ARB_FAILED;
            }

            MuzakArbitrationState *state = [[MuzakArbitrationState alloc] init];
            if (state == nil) {
                return MUZAK_ARB_FAILED;
            }

            [AVAudioRoutingArbiter.sharedRoutingArbiter
                beginArbitrationWithCategory:AVAudioRoutingArbitrationCategoryPlayback
                           completionHandler:^(BOOL defaultDeviceChanged, NSError * _Nullable error) {
                os_unfair_lock_lock(&state->_lock);
                if (!state->_completed) {
                    state->_completed = YES;
                    state->_status = (error != nil)
                        ? MUZAK_ARB_FAILED
                        : (defaultDeviceChanged
                            ? MUZAK_ARB_COMPLETED_CHANGED
                            : MUZAK_ARB_COMPLETED_UNCHANGED);
                }
                os_unfair_lock_unlock(&state->_lock);
                dispatch_semaphore_signal(state->_sem);
            }];

            uint64_t clamped_ms = timeout_ms > MUZAK_ARB_MAX_TIMEOUT_MS
                ? MUZAK_ARB_MAX_TIMEOUT_MS
                : timeout_ms;
            dispatch_time_t deadline = dispatch_time(
                DISPATCH_TIME_NOW,
                (int64_t)(clamped_ms * (uint64_t)NSEC_PER_MSEC));
            (void)dispatch_semaphore_wait(state->_sem, deadline);

            int32_t result = MUZAK_ARB_TIMED_OUT;
            os_unfair_lock_lock(&state->_lock);
            if (state->_completed) {
                result = state->_status;
            } else {
                state->_completed = YES;
                result = MUZAK_ARB_TIMED_OUT;
            }
            os_unfair_lock_unlock(&state->_lock);
            return result;
        }
        return MUZAK_ARB_UNSUPPORTED;
    }
}

void muzak_routing_arbiter_leave(void) {
    @autoreleasepool {
        if (@available(macOS 11.0, *)) {
            [AVAudioRoutingArbiter.sharedRoutingArbiter leaveArbitration];
        }
    }
}
