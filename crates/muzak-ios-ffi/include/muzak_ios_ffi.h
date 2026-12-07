#ifndef MUZAK_IOS_FFI_H
#define MUZAK_IOS_FFI_H

#include <stdint.h>
#include <stddef.h>
#include <stdbool.h>

#ifdef __cplusplus
extern "C" {
#endif

char *muzak_ios_init(const char *data_dir);
char *muzak_ios_call(const char *req_json);
void muzak_ios_free_string(char *ptr);
void muzak_ios_shutdown(void);

char *muzak_ios_spotify_load(const char *track_id, const char *quality, uint32_t start_position_ms);
int32_t muzak_ios_spotify_read_pcm(float *out_buf, size_t max_samples);
bool muzak_ios_spotify_seek(uint32_t position_ms);
void muzak_ios_spotify_set_paused(bool paused);
void muzak_ios_spotify_stop(void);
uint32_t muzak_ios_spotify_duration_ms(void);

#ifdef __cplusplus
}
#endif

#endif // MUZAK_IOS_FFI_H
