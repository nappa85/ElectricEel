/*
 * The app's secrets in Sailfish Secrets (helper/src/vault.rs): the phone
 * key's private key, Home Assistant's access token and Tesla's refresh
 * token, each a secret by its name (vault.rs PHONE_KEY,
 * HOME_ASSISTANT_TOKEN, FLEET_REFRESH_TOKEN).
 *
 * They are secrets in an app-owned collection (OwnerOnlyMode) of the
 * default encrypted storage plugin, encrypted with the device lock key.
 *
 * The daemon does not follow the phone's lock screen. A device-locked
 * collection starts locked whenever the daemon starts (every boot), and
 * opening it takes a system prompt (via polkit; right after the phone unlock
 * it only asks to allow access). DeviceLockKeepUnlocked then keeps it open
 * until the daemon stops; DeviceLockRelock would lock it again after every
 * access. So the first interactive read after a boot prompts once; reads
 * without interaction fail while the collection is locked.
 *
 * The app reads the key once at startup (interactive: the user just launched
 * it) and writes it only from the pairing page; the phone key itself uses the
 * copy held in Rust memory and never prompts. The tokens are read at their
 * first use and written when connecting or logging in (and by each Tesla
 * refresh, which replaces its token), always on the user's behalf.
 *
 * Uses the GLib C API, not the Qt one: each call runs its own main context
 * on the calling thread, so Rust may call it from any thread, including
 * while the Qt main thread is busy.
 */
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include <gio/gio.h>
#include <sf-secrets.h>
#include <sf-secrets-manager.h>
#include <sf-secrets-secret.h>

enum {
    VAULT_OK = 0,
    VAULT_NOT_FOUND = 1,
    VAULT_FAILED = 2,
};

#define VAULT_COLLECTION "electriceel"
/* Secrets are named by the caller (vault.rs): "phone_key", the private key;
 * "home_assistant_token", Home Assistant's access token;
 * "fleet_refresh_token", the Tesla login's refresh token. */
/* An interactive call waits for the user, up to the D-Bus reply timeout the
 * C API leaves at its default (25 s). The limits are a whole session's, all
 * its calls together (a store is up to four: open, create the collection,
 * delete, set): quitting allows one session's time (vault.rs PROMPT_LIMIT,
 * runtime.rs SHUTDOWN_LIMIT), and cut between a delete and its set, a
 * secret would be lost. */
#define VAULT_TIMEOUT_SECONDS 30
#define VAULT_INTERACTIVE_TIMEOUT_SECONDS 60

typedef struct {
    GMainContext *context;
    GCancellable *cancellable;
    GSource *timeout;
    GAsyncResult *result;
} Call;

typedef struct {
    GMainContext *context;
    SfSecretsManager *manager;
    /* When every call of the session must have ended (g_get_monotonic_time). */
    gint64 deadline;
} Session;

static void call_done(GObject *source, GAsyncResult *result, gpointer data)
{
    (void)source;
    ((Call *)data)->result = g_object_ref(result);
}

static gboolean call_timed_out(gpointer cancellable)
{
    g_cancellable_cancel(cancellable);
    return G_SOURCE_REMOVE;
}

static void call_begin(Call *call, Session *session)
{
    call->context = session->context;
    call->result = NULL;
    call->cancellable = g_cancellable_new();
    /* What is left of the session's time: past it, cancelled at once. */
    gint64 left = (session->deadline - g_get_monotonic_time()) / 1000;
    call->timeout = g_timeout_source_new(left > 0 ? (guint)left : 0);
    g_source_set_callback(call->timeout, call_timed_out, call->cancellable, NULL);
    g_source_attach(call->timeout, call->context);
}

/* Runs the context until the call completes (or is cancelled by the
 * timeout, which completes it with an error). The caller unrefs the result. */
static GAsyncResult *call_wait(Call *call)
{
    while (!call->result)
        g_main_context_iteration(call->context, TRUE);
    g_source_destroy(call->timeout);
    g_source_unref(call->timeout);
    g_object_unref(call->cancellable);
    return call->result;
}

/* With `interactive`, the daemon may show the system unlock prompt. */
static gboolean session_open(Session *session, int interactive, GError **error)
{
    Call call;
    GAsyncResult *result;

    session->context = g_main_context_new();
    session->manager = NULL;
    session->deadline = g_get_monotonic_time()
            + (gint64)(interactive ? VAULT_INTERACTIVE_TIMEOUT_SECONDS : VAULT_TIMEOUT_SECONDS)
              * G_USEC_PER_SEC;
    g_main_context_push_thread_default(session->context);

    call_begin(&call, session);
    sf_secrets_manager_new(call.cancellable, call_done, &call);
    result = call_wait(&call);
    session->manager = sf_secrets_manager_new_finish(result, error);
    g_object_unref(result);
    if (!session->manager)
        return FALSE;
    if (interactive) {
        g_object_set(session->manager, "user-interaction-mode",
                     (guint)SF_SECRETS_USER_INTERACTION_MODE_SYSTEM, NULL);
    }
    return TRUE;
}

static void session_close(Session *session)
{
    if (session->manager)
        g_object_unref(session->manager);
    while (g_main_context_pending(session->context))
        g_main_context_iteration(session->context, FALSE);
    g_main_context_pop_thread_default(session->context);
    g_main_context_unref(session->context);
}

static void wipe(uint8_t *data, size_t length)
{
    /* volatile keeps the compiler from dropping the wipe before free. */
    volatile uint8_t *bytes = data;
    for (size_t i = 0; i < length; ++i)
        bytes[i] = 0;
}

typedef struct {
    uint8_t *data;
    size_t length;
} Copy;

/* GDestroyNotify for a GBytes over a Copy: called with the Copy. */
static void copy_free(gpointer copy)
{
    wipe(((Copy *)copy)->data, ((Copy *)copy)->length);
    g_free(((Copy *)copy)->data);
    g_free(copy);
}

static gboolean is_error(const GError *error, gint code)
{
    return error && error->domain == SF_SECRETS_ERROR && error->code == code;
}

static int fail(GError *error, char **error_out)
{
    *error_out = strdup(error && error->message ? error->message : "secret storage failed");
    if (error)
        g_error_free(error);
    return VAULT_FAILED;
}

int electric_eel_vault_load(const char *name, int interactive, uint8_t **data, size_t *length,
                            char **error_out)
{
    Session session;
    Call call;
    GAsyncResult *result;
    SfSecretsSecret *secret;
    GBytes *bytes = NULL;
    GError *error = NULL;
    int status;

    *data = NULL;
    *length = 0;
    *error_out = NULL;

    if (!session_open(&session, interactive, &error)) {
        status = fail(error, error_out);
        goto out;
    }

    call_begin(&call, &session);
    sf_secrets_manager_get_secret(session.manager, name, VAULT_COLLECTION,
                                  SF_SECRETS_DEAFULT_ENCRYPTED_STORAGE_PLUGIN,
                                  call.cancellable, call_done, &call);
    result = call_wait(&call);
    secret = sf_secrets_manager_get_secret_finish(result, &error);
    g_object_unref(result);

    if (!secret) {
        if (is_error(error, SF_SECRETS_ERROR_INVALID_SECRET)
                || is_error(error, SF_SECRETS_ERROR_INVALID_COLLECTION)) {
            g_error_free(error);
            status = VAULT_NOT_FOUND;
        } else {
            status = fail(error, error_out);
        }
        goto out;
    }

    g_object_ref_sink(secret);
    g_object_get(secret, "data", &bytes, NULL);
    g_object_unref(secret);
    if (bytes) {
        gsize size = 0;
        /* Takes the buffer without a copy when this is the last reference,
         * so electric_eel_vault_free can wipe it. */
        *data = g_bytes_unref_to_data(bytes, &size);
        *length = size;
    }
    status = VAULT_OK;

out:
    session_close(&session);
    return status;
}

/* Deletes the secret `name` on an open session. Already gone (or never
 * stored, or no collection yet) is not an error: the result is the same. */
static int delete_in(Session *session, const char *name, char **error_out)
{
    Call call;
    GAsyncResult *result;
    GError *error = NULL;
    int status = VAULT_OK;

    call_begin(&call, session);
    sf_secrets_manager_delete_secret_by_name(session->manager, name, VAULT_COLLECTION,
                                             SF_SECRETS_DEAFULT_ENCRYPTED_STORAGE_PLUGIN,
                                             call.cancellable, call_done, &call);
    result = call_wait(&call);
    if (!sf_secrets_manager_delete_secret_finish(result, &error)
            && !is_error(error, SF_SECRETS_ERROR_INVALID_SECRET)
            && !is_error(error, SF_SECRETS_ERROR_INVALID_COLLECTION))
        status = fail(error, error_out);
    else
        g_clear_error(&error);
    g_object_unref(result);
    return status;
}

int electric_eel_vault_store(const char *name, const uint8_t *data, size_t length, char **error_out)
{
    Session session;
    Call call;
    GAsyncResult *result;
    SfSecretsSecret *secret;
    GBytes *bytes;
    Copy *copy;
    GError *error = NULL;
    int status = VAULT_OK;

    *error_out = NULL;

    /* Writes come from the user (startup, pairing page): they may prompt. */
    if (!session_open(&session, 1, &error)) {
        status = fail(error, error_out);
        goto out;
    }

    call_begin(&call, &session);
    sf_secrets_manager_create_collection(session.manager,
                                         SF_SECRETS_DEAFULT_ENCRYPTED_STORAGE_PLUGIN,
                                         SF_SECRETS_DEAFULT_ENCRYPTED_STORAGE_PLUGIN,
                                         NULL, VAULT_COLLECTION,
                                         SF_SECRETS_DEVICE_UNLOCK_SEMANTIC_KEEP_UNLOCKED,
                                         SF_SECRETS_ACCESS_CONTROL_MODE_OWNER_ONLY,
                                         call.cancellable, call_done, &call);
    result = call_wait(&call);
    if (!sf_secrets_manager_create_collection_finish(result, &error)
            && !is_error(error, SF_SECRETS_ERROR_COLLECTION_ALREADY_EXISTS)) {
        g_object_unref(result);
        status = fail(error, error_out);
        goto out;
    }
    g_object_unref(result);
    g_clear_error(&error);

    /* The daemon refuses to overwrite a secret: delete the old one first. */
    status = delete_in(&session, name, error_out);
    if (status != VAULT_OK)
        goto out;

    /* A private copy, wiped when the request lets go of it. */
    copy = g_new(Copy, 1);
    copy->data = g_malloc(length ? length : 1);
    copy->length = length;
    memcpy(copy->data, data, length);
    bytes = g_bytes_new_with_free_func(copy->data, length, copy_free, copy);
    /* Floating: sf_secrets_manager_set_secret takes ownership. */
    secret = g_object_new(SF_TYPE_SECRETS_SECRET,
                          "name", name,
                          "collection-name", VAULT_COLLECTION,
                          "plugin-name", SF_SECRETS_DEAFULT_ENCRYPTED_STORAGE_PLUGIN,
                          "data", bytes,
                          NULL);
    g_bytes_unref(bytes);

    call_begin(&call, &session);
    sf_secrets_manager_set_secret(session.manager, secret, call.cancellable, call_done, &call);
    result = call_wait(&call);
    if (!sf_secrets_manager_set_secret_finish(result, &error))
        status = fail(error, error_out);
    g_object_unref(result);

out:
    session_close(&session);
    return status;
}

/* Deletes the secret `name`. Already gone (or never stored) is not an
 * error: the result is the same. A user's action: it may prompt. */
int electric_eel_vault_delete(const char *name, char **error_out)
{
    Session session;
    GError *error = NULL;
    int status = VAULT_OK;

    *error_out = NULL;

    if (!session_open(&session, 1, &error)) {
        status = fail(error, error_out);
        goto out;
    }
    status = delete_in(&session, name, error_out);

out:
    session_close(&session);
    return status;
}

void electric_eel_vault_free(uint8_t *data, size_t length)
{
    if (!data)
        return;
    wipe(data, length);
    g_free(data);
}

void electric_eel_vault_free_error(char *error)
{
    free(error);
}
