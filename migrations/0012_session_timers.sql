create table session_timers (
    agent text not null,
    key text not null,
    id text not null,
    due_at timestamptz not null,
    timer jsonb not null,
    primary key (agent, key, id),
    foreign key (agent, key) references sessions (agent, key) on delete cascade
);
create index session_timers_due on session_timers (due_at);
