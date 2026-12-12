-- Run against an isolated database after pool.sql and runtime-channel.sql.
begin;
insert into borrowed.runtime_releases values (1,'manifest','sig'),(2,'next','sig');
insert into borrowed.runtime_head values (true,1);
insert into borrowed.runtime_parts values (1,'limactl',0,'active'),(2,'limactl',0,'staged');
set local role citrus_borrowed;
do $$
begin
    assert (select generation=1 from borrowed.runtime_info());
    assert borrowed.runtime_part(1,'limactl',0)='active'::bytea;
    assert borrowed.runtime_part(1,'limactl',1) is null;
    assert borrowed.runtime_part(1,'../pool',0) is null;
    assert borrowed.runtime_part(2,'limactl',0) is null;
    assert not has_table_privilege('borrowed.runtime_head','insert');
    assert not has_table_privilege('borrowed.runtime_parts','select');
end $$;
reset role;
update borrowed.runtime_head set generation=2;
set local role citrus_borrowed;
do $$
begin
    assert (select generation=2 from borrowed.runtime_info());
    assert borrowed.runtime_part(2,'limactl',0)='staged'::bytea;
    assert borrowed.runtime_part(1,'limactl',0) is null;
end $$;
rollback;
