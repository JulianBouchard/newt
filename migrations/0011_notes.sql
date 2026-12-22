create table notes (
    agent text not null,
    key text not null,
    notes jsonb not null,
    primary key (agent, key),
    foreign key (agent, key) references sessions (agent, key) on delete cascade
);
