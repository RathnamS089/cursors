// C interface of the Rust core (src/lib.rs). JSON strings in and out; free results with fx_free.
#pragma once

char *fx_login_command(const char *agent);
void fx_free(char *s);
typedef void (*fx_trio_cb)(const char *event_json, void *ctx);
char *fx_trio_vote(const char *request_json);
char *fx_trio_vote_stream(const char *request_json, fx_trio_cb cb, void *ctx);
void fx_trio_record(const char *repo, const char *line);
char *fx_agent_auth_status(void);
char *fx_swarm_poll(const char *repo);
char *fx_swarm_run_stream(const char *request_json, fx_trio_cb cb, void *ctx);
char *fx_freefall_status(void);
