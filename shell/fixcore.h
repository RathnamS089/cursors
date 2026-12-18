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
char *fx_watch(const char *repo);
char *fx_watch_goal(const char *request_json);
void fx_watch_remove_goal(unsigned int id);
char *fx_watch_fixture(void);
char *fx_watch_screen(const char *front_json);
char *fx_watch_send(const char *request_json);
void fx_watch_dismiss(unsigned int id);
char *fx_converse_start(const char *request_json);
void fx_converse_stop(unsigned int id);
void fx_auto_set(_Bool on);
char *fx_converse_run(unsigned int id);
void fx_converse_close(unsigned int id);
char *fx_cursors(int fixture);
void fx_free(char *s);
char *fx_trio_vote(const char *request_json);
void fx_trio_record(const char *repo, const char *line);
