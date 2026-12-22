#include <stddef.h>
#include <stdint.h>

#include <orator.h>

_Static_assert(sizeof(int) == 4, "Lector's Orator adapter requires a 32-bit c_int");
_Static_assert(sizeof(orator_status_t) == sizeof(int),
               "orator_status_t must use the documented c_int ABI");

_Static_assert(sizeof(orator_params_t) == 12,
               "orator_params_t layout changed");
_Static_assert(offsetof(orator_params_t, rate) == 0 &&
                   offsetof(orator_params_t, pitch) == 4 &&
                   offsetof(orator_params_t, volume) == 8,
               "orator_params_t field offsets changed");

_Static_assert(sizeof(orator_voice_info_t) == 5 * sizeof(const char *),
               "orator_voice_info_t layout changed");
_Static_assert(offsetof(orator_voice_info_t, id) == 0 &&
                   offsetof(orator_voice_info_t, name) == sizeof(const char *) &&
                   offsetof(orator_voice_info_t, language) == 2 * sizeof(const char *) &&
                   offsetof(orator_voice_info_t, gender) == 3 * sizeof(const char *) &&
                   offsetof(orator_voice_info_t, sample_rate) == 4 * sizeof(const char *),
               "orator_voice_info_t field offsets changed");

_Static_assert(sizeof(orator_playback_mark_t) == 3 * sizeof(size_t),
               "orator_playback_mark_t layout changed");
_Static_assert(offsetof(orator_playback_mark_t, start_byte) == 0 &&
                   offsetof(orator_playback_mark_t, end_byte) == sizeof(size_t) &&
                   offsetof(orator_playback_mark_t, sample_offset) == 2 * sizeof(size_t),
               "orator_playback_mark_t field offsets changed");

_Static_assert(ORATOR_OK == 0 &&
                   ORATOR_EOF == 1 &&
                   ORATOR_ERR_INVALID_ARG == -1 &&
                   ORATOR_ERR_IO == -2 &&
                   ORATOR_ERR_BAD_FORMAT == -3 &&
                   ORATOR_ERR_OOM == -4 &&
                   ORATOR_ERR_CANCELLED == -5 &&
                   ORATOR_ERR_VOICE_NOT_FOUND == -6,
               "orator_status_t enum values changed");
