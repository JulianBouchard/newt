alter table sessions
    add column spent_day integer not null default 0,
    add column spent_micros bigint not null default 0;
