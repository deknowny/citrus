-- Apply after native.sql alongside brokers that support game.godot-render.
begin;
create table if not exists borrowed.renders (
    run text not null,
    check_name text not null check (check_name='game.godot-render'),
    cast_png bytea not null check (octet_length(cast_png) between 8 and 8388608),
    impact_png bytea not null check (octet_length(impact_png) between 8 and 8388608),
    video_mp4 bytea not null check (octet_length(video_mp4) between 12 and 50331648),
    primary key(run,check_name),
    foreign key(run,check_name) references citrus.jobs on delete cascade
);
revoke all on borrowed.renders from public,citrus_borrowed;

create or replace function borrowed.finish_render(token text, elapsed real,
        cast_frame bytea, impact_frame bytea, video bytea)
returns boolean language plpgsql security definer set search_path=pg_catalog,pg_temp as $$
declare render_run text;
begin
    perform pg_advisory_xact_lock(74658);
    select j.run into render_run
    from borrowed.inputs i join borrowed.offers o using(run,check_name)
    join citrus.jobs j using(run,check_name)
    join citrus.runs r on r.id=j.run
    where i.ticket=token::uuid and i.worker_slot is not null and o.vm_assets is null
      and r.repo='local:element-duel-demo' and r.state='open' and j.state='claimed'
      and j.agent='macbook' and j.check_name='game.godot-render'
      and j.outputs='{c-woodcut-cast.png,c-woodcut-impact.png,c-woodcut.mp4}'
      and i.last_beat>now()-interval '45 seconds'
    for update of j;
    if not found or elapsed is null or elapsed not between 0 and 900
       or not exists(select from citrus.agents where name='macbook' and state='ready'
                     and seen>now()-interval '45 seconds') then
        return false;
    end if;
    if cast_frame is null or impact_frame is null or video is null
       or octet_length(cast_frame) not between 8 and 8388608
       or octet_length(impact_frame) not between 8 and 8388608
       or octet_length(video) not between 12 and 50331648
       or substring(cast_frame from 1 for 8) <> decode('89504e470d0a1a0a','hex')
       or substring(impact_frame from 1 for 8) <> decode('89504e470d0a1a0a','hex')
       or substring(video from 5 for 4) <> convert_to('ftyp','UTF8') then
        return false;
    end if;
    insert into borrowed.renders values (render_run,'game.godot-render',cast_frame,impact_frame,video);
    if not borrowed.report_slot(token,'pass',elapsed) then
        raise exception 'Godot render lease expired before commit';
    end if;
    if not exists (
        select from citrus.jobs where run=render_run and check_name='game.godot-render'
        and state='done' and result='passed'
    ) then
        raise exception 'Godot render lease expired before commit';
    end if;
    return true;
end $$;
revoke all on function borrowed.finish_render(text,real,bytea,bytea,bytea) from public;
grant execute on function borrowed.finish_render(text,real,bytea,bytea,bytea) to citrus_borrowed;
commit;
