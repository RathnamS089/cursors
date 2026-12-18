// C interface of the Rust core (src/lib.rs). JSON strings in and out; free results with fx_free.
#pragma once

char *fx_init(void);
char *fx_snapshot(void);
char *fx_set_repo(const char *path);
void fx_set_gemini_model(const char *model);
char *fx_submit(const char *request_json);
char *fx_accept(const char *job, const char *agent);
char *fx_discard(const char *job, const char *agent);
void fx_refresh_sign_in(void);
char *fx_login_command(const char *agent);
void fx_clear_talk(void);
char *fx_trace(void);
void fx_free(char *s);
