#pragma once

#include <stdarg.h>

// Module-local diagnostics: formatting and bounded enqueue only, with no UART,
// overlay redraw or filesystem access on the graphics producer.
void graphics_diagnostics_printf(const char *format, ...);
void graphics_diagnostics_vprintf(const char *format, va_list args);

// Called by the permanent graphics worker after root/CPU queues are ready.
// A dedicated boot-lived task owns all file operations and retry offsets.
bool graphics_diagnostics_start();
