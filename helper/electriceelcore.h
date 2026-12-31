#include <stdarg.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdlib.h>

typedef struct Runtime Runtime;

/**
 * Queue one typed JSON UI action without blocking on vehicle work.
 * # Safety
 * `runtime` must be live; `request` must be a NUL-terminated UTF-8 string.
 */
bool runtime_submit(struct Runtime *runtime, const char *request);

/**
 * Whether the login page's `url` is at the redirect address `redirect`
 * (`fleet::is_redirect`): the page stops there. The core checks the answer
 * again, with the login's state; asked here so the two never disagree.
 * # Safety
 * `url` and `redirect` must be NUL-terminated strings (or NULL: false).
 */
bool fleet_is_redirect(const char *url, const char *redirect);

/**
 * Attach a UI sink, or detach with NULL. Detachment waits for in-flight
 * callbacks, so the UI can safely destroy its context after this returns.
 * # Safety
 * `runtime` must be live. The callback must copy its borrowed JSON and return
 * immediately, without re-entering this ABI. `context` stays live until detach.
 */
void runtime_observe(struct Runtime *runtime, void (*callback)(void*, const char*), void *context);

/**
 * Run the application lifecycle from the executable's forwarding entrypoint.
 *
 * # Safety
 * `arguments` must contain `argument_count` valid C argument strings and remain
 * live until this function returns, as required by Qt's application setup.
 */
int electric_eel_app_main(int argument_count, char **arguments);
