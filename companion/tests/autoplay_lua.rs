#![cfg(windows)]

// Executes the renderer's pure autoplay decisions with Beatblock's own Lua 5.1
// runtime. Native note classes retain ownership of scoring and sound playback;
// this test locks the perfect/avoid decisions and their one-shot guard inputs.
use std::{
    ffi::{c_char, c_int, c_void, CStr},
    os::windows::ffi::OsStrExt,
    path::PathBuf,
};
use windows_sys::Win32::{
    Foundation::FreeLibrary,
    System::LibraryLoader::{GetProcAddress, LoadLibraryW},
};

type LuaNewState = unsafe extern "C" fn() -> *mut c_void;
type LuaOpenLibs = unsafe extern "C" fn(*mut c_void);
type LuaLoadBuffer =
    unsafe extern "C" fn(*mut c_void, *const c_char, usize, *const c_char) -> c_int;
type LuaPCall = unsafe extern "C" fn(*mut c_void, c_int, c_int, c_int) -> c_int;
type LuaToString = unsafe extern "C" fn(*mut c_void, c_int, *mut usize) -> *const c_char;
type LuaClose = unsafe extern "C" fn(*mut c_void);

#[test]
fn canonical_autoplay_uses_native_one_shot_guards_and_avoids_hazards() {
    let renderer = include_str!("../../mod/shared/bbt/renderer.lua");
    let scenarios = r#"
Block={checkTouchingPaddle=function() return false,true end}
MineHold={checkTouchingPaddle=function() return true end}
local ordinaryProfile={options={
  accessibility={taps='default',sides='default'},
  audio={hitsounds=false,sfxvolume=0,musicvolume=0}
}}
savedata=ordinaryProfile
Renderer.autoplay=false
Renderer.installAutoplayHooks()
assert(ordinaryProfile.options.accessibility.taps=='default')
assert(ordinaryProfile.options.accessibility.sides=='default')
assert(ordinaryProfile.options.audio.hitsounds==false)
assert(ordinaryProfile.options.audio.sfxvolume==0)
assert(ordinaryProfile.options.audio.musicvolume==0)

local autoplayProfile={options={
  accessibility={taps='default',sides='default'},
  audio={hitsounds=false,sfxvolume=0,musicvolume=0}
}}
savedata=autoplayProfile
local saveCalls,jsonSaveCalls=0,0
sdfunc={save=function() saveCalls=saveCalls+1 end}
dpf={saveJson=function() jsonSaveCalls=jsonSaveCalls+1 end}
Renderer.autoplay=true
Renderer.autoplayHooksInstalled=false
Renderer.disableProfilePersistence()
Renderer.installAutoplayHooks()
sdfunc.save()
dpf.saveJson()
assert(saveCalls==0 and jsonSaveCalls==0)
assert(savedata.options.accessibility.taps=='auto')
assert(savedata.options.accessibility.sides=='auto')
assert(savedata.options.audio.hitsounds==true)
assert(savedata.options.audio.sfxvolume>0)
assert(savedata.options.audio.musicvolume>0)
assert(ordinaryProfile.options.accessibility.taps=='default')
assert(ordinaryProfile.options.accessibility.sides=='default')
assert(ordinaryProfile.options.audio.hitsounds==false)
assert(ordinaryProfile.options.audio.sfxvolume==0)
assert(ordinaryProfile.options.audio.musicvolume==0)

local function positiveCollision(name)
  local note={name=name,hitYet=false}
  local nativeHits=0
  for _=1,3 do
    local hit,barely=Block.checkTouchingPaddle(note)
    assert(hit and not barely)
    if hit and not note.hitYet then
      note.hitYet=true
      nativeHits=nativeHits+1
    end
  end
  assert(nativeHits==1,name..' produced a duplicate native hit')
end

positiveCollision('block')
positiveCollision('bounce')

local hold={name='hold',hitYet=false,reachedEnd=false}
local holdStartHits,holdEndHits=0,0
for _=1,3 do
  local hit,barely=Block.checkTouchingPaddle(hold)
  assert(hit and not barely)
  if hit and not hold.hitYet then hold.hitYet=true; holdStartHits=holdStartHits+1 end
  if hit and not hold.reachedEnd then hold.reachedEnd=true; holdEndHits=holdEndHits+1 end
end
assert(holdStartHits==1 and holdEndHits==1)

local side={sideHitYet=false,hitsoundPlayed=false}
local sideHits=0
for _=1,3 do
  if savedata.options.accessibility.sides=='auto' then side.sideHitYet=true end
  if side.sideHitYet and not side.hitsoundPlayed then
    side.hitsoundPlayed=true
    sideHits=sideHits+1
  end
end
assert(sideHits==1)

local extraTap={hitYet=false}
local extraTapHits=0
for _=1,3 do
  local tapHit=savedata.options.accessibility.taps=='auto'
  if tapHit and not extraTap.hitYet then
    extraTap.hitYet=true
    extraTapHits=extraTapHits+1
  end
end
assert(extraTapHits==1)

local mineHit,mineBarely=Block.checkTouchingPaddle({name='mine'})
assert(not mineHit and not mineBarely)
local mineHoldHit=MineHold.checkTouchingPaddle({name='mineHold'})
assert(not mineHoldHit)
"#;
    execute(&format!(
        r#"
local originalGetenv=os.getenv
os.getenv=function(name)
  if name=='BBT_RENDERER_AUTOPLAY' then return '1' end
  if name=='BBT_RENDERER_STREAM' then return 'AUTOPLAY' end
  if name=='BBT_RENDERER_AUDIO' then return '1' end
  if name=='BBT_RENDERER_STATE_PATH' then return 'autoplay.bbtstate' end
  if name=='BBT_RENDERER_ERROR_PATH' then return 'autoplay.bbterror' end
  return originalGetenv(name)
end
local Renderer=(function()
{renderer}
end)()
os.getenv=originalGetenv
local mockTime=0
local mockTitle='Beatblock'
love={{
  timer={{getTime=function() return mockTime end}},
  window={{
    getTitle=function() return mockTitle end,
    setTitle=function(value) mockTitle=value end,
  }},
}}
assert(Renderer.ensureWindowIdentity(true))
assert(mockTitle=='Beatblock Online Autoplay')
-- A later native reset must be corrected after the bounded poll interval.
mockTitle='Beatblock'
mockTime=2
assert(Renderer.ensureWindowIdentity(false))
assert(mockTitle=='Beatblock Online Autoplay')
assert(Renderer.decodeHexUtf8('437573746f6d204c6576656c732f323465656576302defbfa52f')
  == 'Custom Levels/24eeev0-\239\191\165/')
assert(Renderer.decodeHexUtf8('e8b685e7baa7e99abee5baa6') == '\232\182\133\231\186\167\233\154\190\229\186\166')
assert(Renderer.decodeHexUtf8('not-hex') == nil)
assert(Renderer.decodeHexUtf8('abc') == nil)
os.getenv=function(name)
  if name=='BBT_RENDERER_CHART_HEX' then
    return '437573746f6d204c6576656c732f323465656576302defbfa52f'
  end
  if name=='BBT_RENDERER_CHART' then return 'lossy-legacy-value' end
  if name=='BBT_RENDERER_VARIANT' then return 'ASCII fallback' end
end
assert(Renderer.readUtf8Environment('BBT_RENDERER_CHART_HEX', 'BBT_RENDERER_CHART')
  == 'Custom Levels/24eeev0-\239\191\165/')
assert(Renderer.readUtf8Environment('BBT_RENDERER_VARIANT_HEX', 'BBT_RENDERER_VARIANT')
  == 'ASCII fallback')
os.getenv=originalGetenv
{scenarios}
"#
    ));
}

#[test]
fn room_modifiers_override_gameplay_without_persisting_local_preferences() {
    let core = include_str!("../../mod/shared/bbt/core.lua");
    let online = include_str!("../../mod/shared/bbt/online_state.lua");
    let scenarios = r#"
local localPreferences={vfx='none',taps='auto',sides='auto',barelies='lenient'}
savedata={options={accessibility=localPreferences}}
local persisted={}
local nativeSave=function(marker)
  persisted={
    vfx=savedata.options.accessibility.vfx,
    taps=savedata.options.accessibility.taps,
    sides=savedata.options.accessibility.sides,
    barelies=savedata.options.accessibility.barelies,
  }
  return 'saved-'..tostring(marker)
end
sdfunc={save=nativeSave}

local policy,modifierError=BBT.applyRoomModifiers({modifiers={
  rate=1.7,vfx='decreased',taps='strict',sides='lenient',barelies='strict',restartOn='miss'
}})
assert(policy and not modifierError)
assert(policy.rate==1.7 and policy.restartOn=='miss')
assert(savedata.options.accessibility.vfx=='decreased')
assert(savedata.options.accessibility.taps=='strict')
assert(savedata.options.accessibility.sides=='lenient')
assert(savedata.options.accessibility.barelies=='strict')

assert(sdfunc.save('preferences')=='saved-preferences')
assert(persisted.vfx=='none' and persisted.taps=='auto')
assert(persisted.sides=='auto' and persisted.barelies=='lenient')
assert(savedata.options.accessibility.vfx=='decreased')
assert(savedata.options.accessibility.taps=='strict')

local previousGameState={leave=function() end}
cs=previousGameState
bs={load=function(name)
  assert(name=='Game')
  return {init=function(self) self.initialized=true end}
end}
GameManager={transferStateData=function(_,nextState)
  nextState.rateMod=4.0
  nextState.restartOn='barely'
end}
BBT.context.sessionId='player-1'
BBT.lastLobby={id='room',lifecycle='countdown',modifiers={
  rate=1.7,vfx='decreased',taps='strict',sides='lenient',barelies='strict',restartOn='miss'
},participants={
  {sessionId='player-1',displayName='Player',role='player',admitted=true}
}}
BBT.localChart={levelPath='levels/test/',variantInfo={},levelData={},soundData={}}
BBT.chartVerified=true
BBT.scheduledStartTimeMs=0
BBT.launching=false
assert(BBT.maybeLaunchScheduledChart())
assert(cs.initialized==true)
assert(cs.rateMod==1.7 and cs.restartOn=='miss')

    package.preload['bbt.dashboard_model']=function() return {} end
    package.preload['bbt.dashboard_components']=function()
      return {new=function() return {} end}
    end
    Gamestate={new=function(_,name)
      local state={name=name}
      function state:setInit(callback) self.init=callback end
      function state:setUpdate(callback) self.updateState=callback end
      function state:setBgDraw(callback) self.bgDrawState=callback end
      function state:setFgDraw(callback) self.drawState=callback end
      return state
    end}
    love={graphics={setFont=function() end},keyboard={setTextInput=function() end}}
    fonts={digitalDisco={}}
    shuv={pal={},resetPal=function() end,showBadColors=true}
    em={clear=function() end}
    mouse={disableGameplay=function() end}
    BBT.lastLobby={id='room',lifecycle='results',participants={}}
    BBT.startOnlineRuntime=function() end
    BBT.command=function() return 'snapshot-request' end
    local online=(function()
{online}
    end)()()
    online:init()
    assert(sdfunc.save==nativeSave)
assert(savedata.options.accessibility.vfx=='none')
assert(savedata.options.accessibility.taps=='auto')
assert(savedata.options.accessibility.sides=='auto')
assert(savedata.options.accessibility.barelies=='lenient')

local sanitized=BBT.roomModifierPolicy({modifiers={
  rate=1.25,vfx='forged',taps='forged',sides='forged',barelies='forged',restartOn='forged'
}})
assert(sanitized.rate==1.0 and sanitized.vfx=='full' and sanitized.taps=='default')
assert(sanitized.sides=='default' and sanitized.barelies=='default' and sanitized.restartOn=='none')
"#;
    let scenarios = scenarios.replace("{online}", online);
    execute(&format!(
        r#"
local BBT=(function()
{core}
end)()
{scenarios}
"#
    ));
}

#[test]
fn reconnect_snapshot_recovers_second_chart_launch_and_lost_advance_ack() {
    let core = include_str!("../../mod/shared/bbt/core.lua");
    let online = include_str!("../../mod/shared/bbt/online_state.lua");
    let scenarios = r#"
BBT.context.sessionId='host-session'
BBT.context.playerName='Host'
BBT.localChart={
  levelPath='levels/Songwheel/Rhythmic Shield/', variantName='Default',
  songName='Rhythmic Shield',expectedMaxHits=321,
  levelData={}, soundData={}, official=true,
}
BBT.launching=true
BBT.wasRunReady=true
BBT.context.runId='completed-run'
BBT.resetChartLaunchState()
assert(BBT.launching==false and BBT.wasRunReady==false)
assert(BBT.context.runId==nil and BBT.runSequence==0)

local recoveredRoom={
  id='room',name='QA',hostSessionId='host-session',lifecycle='countdown',
  scheduledStartTimeMs=0,
  chart={hash='second-hash',packageName='levels/Songwheel/Rhythmic Shield/',
    variant='Default',expectedMaxHits=321,official=true},
  participants={{sessionId='host-session',displayName='Host',role='host',admitted=true,verified=true}},
}
local unrelated={
  id='room',name='QA',hostSessionId='host-session',lifecycle='countdown',
  scheduledStartTimeMs=0,
  chart={hash='wrong-hash',packageName='levels/Songwheel/Other/',
    variant='Default',expectedMaxHits=321,official=true},
  participants=recoveredRoom.participants,
}
assert(not BBT.applyRoomSnapshot(unrelated),'snapshot blessed a different chart identity')
assert(BBT.localChart.hash==nil and BBT.chartVerified==false)
assert(BBT.applyRoomSnapshot(recoveredRoom))
assert(BBT.scheduledStartTimeMs==0 and BBT.chartVerified==true)
assert(BBT.localChart.hash=='second-hash')

local previous={leave=function() end}
cs=previous
local launchedState=nil
bs={load=function(name)
  assert(name=='Game')
  return {init=function(self) self.initialized=true; launchedState=self end}
end}
GameManager={transferStateData=function() end}
savedata={options={accessibility={}}}
sdfunc={save=function() end}
assert(BBT.maybeLaunchScheduledChart(),'recovered second chart did not enter Game: '..
  tostring(BBT.launching)..'/'..tostring(BBT.lastLobby and BBT.lastLobby.lifecycle)..'/'..
  tostring(BBT.chartVerified)..'/'..tostring(BBT.scheduledStartTimeMs))
assert(launchedState==cs and cs.initialized==true,'second chart Game:init was not reached')

package.preload['bbt.dashboard_model']=function() return {} end
package.preload['bbt.dashboard_components']=function()
  return {new=function() return {} end}
end
Gamestate={new=function(_,name)
  local state={name=name}
  function state:setInit(callback) self.init=callback end
  function state:setUpdate(callback) self.updateState=callback end
  function state:setBgDraw(callback) self.bgDrawState=callback end
  function state:setFgDraw(callback) self.drawState=callback end
  return state
end}
love={graphics={setFont=function() end},keyboard={setTextInput=function() end}}
fonts={digitalDisco={}}
shuv={pal={},resetPal=function() end,showBadColors=true}
em={clear=function() end}
mouse={disableGameplay=function() end}
BBT.startOnlineRuntime=function() end
BBT.command=function() return 'snapshot-request' end
BBT.maybeLaunchScheduledChart=function() return false end
local reopened=nil
BBT.openOfficialSelect=function(mode) reopened=mode end
local online=(function()
{online}
end)()()
online:init({workspace='setlist'})
online.advanceRequestId='advance-request'
online.advancePreviousHash='first-hash'
BBT.pendingRequestId=nil
BBT.lastCompletedRequestId=nil
BBT.lastLobby={
  id='room',hostSessionId='host-session',lifecycle='chart_locked',
  chart={hash='first-hash'},participants=recoveredRoom.participants,
}
online:updateState(0)
assert(reopened==nil,'selector reopened before an ACK or authoritative chart change')
assert(online.advanceRequestId=='advance-request','lost ACK continuation was discarded early')
BBT.lastLobby={
  id='room',hostSessionId='host-session',lifecycle='chart_locked',
  chart=recoveredRoom.chart,participants=recoveredRoom.participants,
}
online:updateState(0)
assert(reopened=='verify','lost advance ACK did not reopen official verification')
assert(online.advanceRequestId==nil and online.advancePreviousHash==nil)
"#;
    let scenarios = scenarios.replace("{online}", online);
    execute(&format!(
        r#"
local BBT=(function()
{core}
end)()
{scenarios}
"#
    ));
}

#[test]
fn core_lua_gameplay_and_runtime_bug_regressions() {
    let core = include_str!("../../mod/shared/bbt/core.lua");
    let scenarios = r#"
local channels={}
local function makeChannel()
  local queue={}
  return {
    push=function(_,v) queue[#queue+1]=v end,
    pop=function() if #queue==0 then return nil end return table.remove(queue,1) end,
    peek=function() return queue[1] end,
    clear=function() queue={} end,
    getCount=function() return #queue end,
  }
end
local function getChannel(name)
  channels[name]=channels[name] or makeChannel()
  return channels[name]
end

local fakeTime=10.0
local mounted={}
local unmounted={}
local failMounts=false
local vfsFiles={}
local drawnText={}
local drawnCalls={}
local drawnLines={}
local currentFont=nil
local currentLineWidth=1
local startedThreads={}

love={
  timer={
    getTime=function() return fakeTime end,
    getDelta=function() return 0.016 end,
    sleep=function() end,
  },
  thread={
    getChannel=getChannel,
    newThread=function(src)
      local t={
        source=src,running=false,
        start=function(self,...) self.running=true; self.args={...}; startedThreads[#startedThreads+1]=self end,
        isRunning=function(self) return self.running end,
        getError=function() return nil end,
      }
      return t
    end,
  },
  filesystem={
    mountFullPath=function(path,point,perm)
      if failMounts then return false end
      mounted[#mounted+1]={path=path,point=point,perm=perm}
      vfsFiles[point..'/manifest.json']=true
      return true
    end,
    unmountFullPath=function(path) unmounted[#unmounted+1]=path; return true end,
    getInfo=function(path) return vfsFiles[path] and {type='file'} or nil end,
  },
  graphics={
    setFont=function(f) currentFont=f end,
    getFont=function() return currentFont end,
    setLineWidth=function(w) currentLineWidth=w end,
    getLineWidth=function() return currentLineWidth end,
    line=function(...) drawnLines[#drawnLines+1]={...} end,
    rectangle=function() end,
    printf=function(text,x,y,limit,align)
      drawnText[#drawnText+1]=text
      drawnCalls[#drawnCalls+1]={text=text,x=x,y=y,limit=limit,align=align}
    end,
  },
}
fonts={digitalDisco={},main={}}
project={res={x=600,y=360,cx=300,cy=180}}
color=function() end
dpf={
  loadJson=function(path)
    if path:find('manifest.json',1,true) then
      return {variants={{name='Expert',charter='Tester'}}}
    end
    return nil
  end,
}

-- Minimal deterministic table-passing codec so unit tests can inspect exact envelopes.
local registry={}
local nextToken=0
local encodeShouldFail=false
json={
  encode=function(value)
    if encodeShouldFail then error('simulated encoder failure') end
    nextToken=nextToken+1
    local token='TOK:'..tostring(nextToken)
    registry[token]=value
    return token
  end,
  decode=function(raw)
    if raw=='MALFORMED_JSON' then error('unexpected character') end
    if raw=='NON_TABLE' then return 'plain-string' end
    return registry[raw]
  end,
}
local function pushInbound(msg)
  local token=json.encode(msg)
  getChannel('bbt_inbound'):push(token)
end

BBT.sessionActive=true

-- Bug 1: BBT.currentPlayer() must not hijack Host when guest has stale playerName='Player'.
BBT.context.sessionId='guest-2'
BBT.context.playerName='Player'
pushInbound({
  version=3,type='room.snapshot',payload={
    id='room-1',name='Room',hostSessionId='host-1',lifecycle='ready',
    participants={
      {sessionId='host-1',displayName='Player',role='host',admitted=true,rank=1},
      {sessionId='guest-2',displayName='Alice',role='player',admitted=true,rank=2},
    },
  },
})
BBT.update(0.016)
assert(BBT.context.sessionId=='guest-2','guest sessionId was hijacked by Host')
assert(BBT.context.playerName=='Alice','guest displayName was not synced from participant')
assert(BBT.lastRank==2,'lastRank matched Host by displayName instead of guest by sessionId')
assert(BBT.currentPlayer().sessionId=='guest-2')

-- Bug 2: Directing Host, Spectators, and unadmitted players must NOT launch into Game.
savedata={options={accessibility={vfx='full',taps='default',sides='default',barelies='default'}}}
sdfunc={save=function() end}
bs={load=function() return {init=function(self,...) self.initArgs={...} end} end}
BBT.localChart={levelPath='Custom Levels/A/',variantName='Expert',expectedMaxHits=100,hash='h1'}
BBT.chartVerified=true
BBT.scheduledStartTimeMs=0
BBT.launching=false
BBT.lastLobby={
  id='room-1',lifecycle='countdown',hostSessionId='host-1',
  participants={{sessionId='host-1',displayName='Host',role='spectator',admitted=true}},
}
BBT.context.sessionId='host-1'
assert(BBT.maybeLaunchScheduledChart()==false,'Directing host was launched into Game')
BBT.lastLobby.participants={{sessionId='p-pending',displayName='Pending',role='player',admitted=false}}
BBT.context.sessionId='p-pending'
assert(BBT.maybeLaunchScheduledChart()==false,'Unadmitted player was launched into Game')

-- Bug 3: chart.transfer_complete mounts chart-cache, populates BBT.localChart, and survives snapshots.
local hashA=string.rep('a',64)
BBT.localChart=nil
BBT.chartVerified=false
BBT.lastLobby={
  id='room-1',lifecycle='chart_locked',hostSessionId='host-1',
  chart={hash=hashA,variant='Expert',expectedMaxHits=420,songName='Signal',official=false},
  participants={{sessionId='guest-2',displayName='Alice',role='player',admitted=true}},
}
BBT.context.sessionId='guest-2'
pushInbound({
  version=3,type='chart.transfer_complete',payload={
    requestId='req-1',chartHash=hashA,path='C:/cache/a',variant='Expert',expectedMaxHits=420,songName='Signal',
  },
})
BBT.update(0.016)
assert(BBT.chartVerified==true,'transfer_complete did not mark chartVerified')
assert(BBT.localChart and BBT.localChart.levelPath=='bbt_chart_cache/'..hashA..'/')
assert(BBT.localChart.variantInfo and BBT.localChart.variantInfo.name=='Expert')
assert(BBT.localChart.expectedMaxHits==420 and type(BBT.localChart.soundData)=='table')
assert(#mounted==1 and mounted[1].path=='C:/cache/a')
-- Transferred chart in chart-cache/<sha> must remain verified across room.snapshot even when
-- its cache folder name differs from the host's original chart.packageName.
assert(BBT.applyRoomSnapshot({
  id='room-1',name='Room',hostSessionId='host-1',lifecycle='ready',
  chart={hash=hashA,packageName='HostOriginalFolder',variant='Expert',expectedMaxHits=420,songName='Signal',official=false},
  participants={{sessionId='guest-2',displayName='Alice',role='player',admitted=true,verified=true}},
})==true,'transferred chart lost verification across room.snapshot')
assert(BBT.chartVerified==true)

-- Reconnecting runtime.snapshot must preserve reconnecting status and live room/chart state.
pushInbound({
  version=3,type='runtime.snapshot',payload={
    connection='reconnecting',
    sessionId='guest-2',
    room={
      id='room-1',name='Room',hostSessionId='host-1',lifecycle='ready',
      chart={hash=hashA,packageName='HostOriginalFolder',variant='Expert',expectedMaxHits=420,songName='Signal',official=false},
      participants={{sessionId='guest-2',displayName='Alice',role='player',admitted=true,verified=true}},
    },
    settings={displayName='Alice',hudEnabled=true},
  },
})
BBT.update(0.016)
assert(BBT.connectionStatus=='reconnecting','runtime.snapshot clobbered reconnecting status')
assert(BBT.connected==false,'reconnecting snapshot marked client connected')
assert(BBT.context.sessionId=='guest-2','reconnecting snapshot wiped sessionId')
assert(BBT.lastLobby and BBT.lastLobby.id=='room-1','reconnecting snapshot wiped lastLobby')
assert(BBT.localChart and BBT.localChart.hash==hashA,'reconnecting snapshot wiped localChart')
assert(BBT.mountedChartPath=='C:/cache/a','reconnecting snapshot unmounted active chart')

-- Manual verification for a mismatched path must NOT corrupt BBT.localChart.hash.
pushInbound({
  version=3,type='chart.verification',payload={
    verified=true,hash=string.rep('b',64),levelPath='Custom Levels/Other/',variant='Expert',
  },
})
BBT.update(0.016)
assert(BBT.localChart.hash==hashA,'unrelated chart.verification overwrote localChart.hash')
assert(BBT.chartVerified==false)

-- Mount failure on auto-match must keep chartVerified=false and emit chart.status(verified=false).
failMounts=true
getChannel('bbt_outbound'):clear()
pushInbound({
  version=3,type='chart.verification',payload={
    verified=true,automatic=true,hash=string.rep('c',64),path='C:/cache/missing',variant='Expert',expectedMaxHits=100,
  },
})
BBT.update(0.016)
assert(BBT.chartVerified==false,'mount failure must not report chartVerified=true')
local statusMsg=registry[getChannel('bbt_outbound'):pop()]
assert(statusMsg and statusMsg.type=='chart.status' and statusMsg.payload.verified==false)
failMounts=false

-- Bug 4: Live runtime message clears runtimeStarting=false.
BBT.runtimeStarting=true
BBT.companionConnected=false
pushInbound({version=3,type='runtime.heartbeat',payload={runtimeTimeMs=1000}})
BBT.update(0.016)
assert(BBT.companionConnected==true and BBT.runtimeStarting==false)

-- Bug 6: Offline runtime.ready clears ghost room and requests runtime.snapshot_request;
-- closed room resets lobbyId='offline'; renderer.snapshot persists autoplayAudio.
BBT.lastLobby={id='ghost',lifecycle='ready',participants={}}
BBT.context.lobbyId='ghost'
BBT.context.sessionId='old-sess'
BBT.chartTransfer={state='offer'}
BBT.launching=true
getChannel('bbt_outbound'):clear()
pushInbound({version=3,type='runtime.ready',payload={connection='offline'}})
BBT.update(0.016)
assert(BBT.lastLobby==nil and BBT.context.lobbyId=='offline' and BBT.context.sessionId==nil)
assert(BBT.chartTransfer==nil and BBT.localChart==nil and BBT.launching==false)
local snapReq=registry[getChannel('bbt_outbound'):pop()]
assert(snapReq and snapReq.type=='runtime.snapshot_request')

pushInbound({version=3,type='room.snapshot',payload={id='closed-1',lifecycle='closed',participants={}}})
BBT.update(0.016)
assert(BBT.context.lobbyId=='offline' and not BBT.shouldBlockPause())

pushInbound({version=3,type='renderer.snapshot',payload={renderers={},autoplayAudio={enabled=true,healthy=true}}})
BBT.update(0.016)
assert(BBT.runtimeSnapshot and BBT.runtimeSnapshot.autoplayAudio and BBT.runtimeSnapshot.autoplayAudio.healthy==true)

-- Bug 7: First-chart setlist add must not restore stale localChart; chartTransfer clears on chart change;
-- onQuit clears launching and wasRunReady.
BBT.lastLobby={id='room-2',lifecycle='forming',chart=nil,participants={}}
BBT.localChart={levelPath='Custom Levels/Stale/',hash='stale'}
BBT.chartVerified=true
local fakeMusic={clearOnBeatHooks=function() end,forceUnmute=function() end}
cs={menuMusicManager=fakeMusic,leave=function() end}
bs={load=function() return {init=function() end} end}
BBT.openChartSelect('setlist')
assert(BBT.chartSelectionPrevious==nil,'first-chart setlist add saved stale chartSelectionPrevious')
BBT.lastLobby={id='room-2',lifecycle='chart_locked',chart={hash=hashA,variant='Expert',expectedMaxHits=100},participants={}}
BBT.chartTransfer={state='offer',requestId='tr-1',chartHash=hashA}
pushInbound({
  version=3,type='room.snapshot',payload={
    id='room-2',lifecycle='chart_locked',
    chart={hash=string.rep('d',64),variant='Expert',expectedMaxHits=100},
    participants={},
  },
})
BBT.update(0.016)
assert(BBT.chartTransfer==nil,'chartTransfer leaked across locked chart hash change')
BBT.launching=true; BBT.wasRunReady=true
BBT.onQuit()
assert(BBT.launching==false and BBT.wasRunReady==false)

-- Bug 8: Rapid exitOnline -> startOnlineRuntime uses distinct generation stop channels.
BBT.disabled=false
BBT.sessionActive=true
BBT.ipcGeneration=1
BBT.ipcControlChannelName='bbt_ipc_control_1'
BBT.exitOnline()
assert(getChannel('bbt_ipc_control_1'):peek()=='stop')
BBT.modPath='../mod/shared'
BBT.startOnlineRuntime()
assert(getChannel('bbt_ipc_control_1'):peek()=='stop','reopen wiped previous worker stop channel')
assert(BBT.ipcGeneration==2 and getChannel('bbt_ipc_generation'):peek()==2)

-- Bug 9: Disabled guard, exact quarter-point accuracy, and Beatblock+ showConnectionIndicator.
BBT.sessionActive=false
BBT.disabled=true
BBT.startOnlineRuntime()
assert(BBT.sessionActive==false,'disabled mod still started Online runtime')
BBT.disabled=false
assert(BBT.accuracy({currentMaxHits=50,misses=7,barelies=1})==85.5,'floating-point truncation in accuracy')
assert(BBT.resultsAccuracy({maxHits=50,misses=7,barelies=1})==85.5,'floating-point truncation in resultsAccuracy')
BBT.hudEnabled=true
BBT.connected=true
BBT.context.lobbyId='room-hud'
BBT.context.sessionId='p1'
BBT.lastLobby={id='room-hud',participants={{sessionId='p1',displayName='P1',role='player',rank=1,accuracy=100}}}
BBT.modConfig={showConnectionIndicator=false}
drawnText={}; drawnCalls={}; drawnLines={}
BBT.drawRaceHud()
assert(drawnText[1]=='1st / 1','Placement headline must show ordinal rank / total')
assert(not drawnText[2]:find('online',1,true) and drawnText[2]:find('place',1,true),'showConnectionIndicator=false must hide connection status')
assert(drawnCalls[1].x==5 and drawnCalls[1].y==5,'Revamped race HUD must anchor to top-left x=5,y=5 away from native top-right HUD')

-- Revamped 1.9.2a in-game race HUD: multiplayer gap/rival, native outline/uiColor, standing bar, drawUI & renderer suppression.
BBT.modConfig={showConnectionIndicator=true}
savedata={options={graphics={showAccuracy=true,showProgressToNextRank='bar'}}}
local outlineCalls=0
local lastOutlineArg=nil
outline=function(fn,col) outlineCalls=outlineCalls+1; lastOutlineArg=col; fn() end
cs={outline=0,outlineOnlyHUD=2,vfx={uiColor=3,drawUI=true}}
BBT.lastLobby={
  id='room-hud',
  participants={
    {sessionId='p-lead',displayName='AliceLongName',role='player',admitted=true,rank=1,accuracy=99.42},
    {sessionId='p1',displayName='P1',role='player',admitted=true,rank=2,accuracy=98.75},
    {sessionId='p-3',displayName='Bob',role='player',admitted=true,rank=3,accuracy=96.10},
    {sessionId='spec-1',displayName='Spec',role='spectator',admitted=true},
  },
}
drawnText={}; drawnCalls={}; drawnLines={}
BBT.drawRaceHud()
assert(outlineCalls==1 and lastOutlineArg==2,'Race HUD must respect cs.outlineOnlyHUD through native outline()')
assert(drawnText[1]=='2nd / 3','Multiplayer race HUD must exclude spectators and show ordinal placement/total')
assert(drawnCalls[1].x==15 and drawnCalls[1].y==5,'Standing bar mode must shift top-left text to x=15')
assert(drawnText[2]:find('place - online',1,true),'Connected race HUD must show clear place/online sublabel')
assert(drawnText[2]:find('-0.67% behind #1',1,true),'Trailing player must see gap behind #1')
assert(drawnText[2]:find('#1 AliceLon. 99.42%',1,true),'Long rival names must truncate cleanly inside top-left safe zone')
assert(#drawnLines==4,'Standing bar must draw 3 track lines + 1 fill line when showProgressToNextRank is enabled')

-- Leader view compares against #2, and showProgressToNextRank='off' omits the standing bar.
savedata.options.graphics.showProgressToNextRank='off'
BBT.context.sessionId='p-lead'
drawnText={}; drawnCalls={}; drawnLines={}
BBT.drawRaceHud()
assert(drawnText[1]=='1st / 3')
assert(drawnCalls[1].x==5,'Default progress=off mode must align race HUD at x=5')
assert(drawnText[2]:find('+0.67% ahead of #2',1,true),'Leader must see lead ahead of #2')
assert(drawnText[2]:find('#2 P1 98.75%',1,true),'Leader must see #2 chasing')
assert(#drawnLines==0,'Progress=off must not draw standing bar lines')

-- Respects cs.vfx.drawUI=false when connected, but still alerts when disconnected.
cs.vfx.drawUI=false
drawnText={}; drawnCalls={}
BBT.drawRaceHud()
assert(#drawnText==0,'Connected race HUD should hide when chart disables drawUI')
BBT.connected=false
BBT.drawRaceHud()
assert(drawnText[1]=='1st / 3' and drawnText[2]:find('place - reconnecting',1,true),'Disconnected status must stay visible even if drawUI=false')
BBT.connected=true
cs.vfx.drawUI=true
outline=nil

-- Bug 10: Unprotected decode/encode and nil payload do not crash.
BBT.sessionActive=true
getChannel('bbt_inbound'):push('MALFORMED_JSON')
getChannel('bbt_inbound'):push('NON_TABLE')
pushInbound({version=3,type='room.snapshot'})
BBT.update(0.016)
getChannel('bbt_outbound'):clear()
assert(BBT.send('test.nan',{bad=0/0,inf=math.huge,neg=-math.huge})==true)
local cleanMsg=registry[getChannel('bbt_outbound'):pop()]
assert(cleanMsg.payload.bad==0 and cleanMsg.payload.inf==0 and cleanMsg.payload.neg==0)
encodeShouldFail=true
assert(BBT.send('test.fail',{})==false and BBT.lastError~=nil)
encodeShouldFail=false

-- Results deduplication: duplicate onResults calls for the same runId emit only once.
BBT.resetChartLaunchState()
BBT.context.runId='run-dedup-1'
BBT.context.lobbyId='room-1'
cs={hits=10,misses=0,barelies=0,combo=10,maxCombo=10,currentMaxHits=10,maxHits=10}
getChannel('bbt_outbound'):clear()
BBT.onResults()
local firstCount=getChannel('bbt_outbound'):getCount()
assert(firstCount==2,'onResults should emit terminal score_delta and run.finished')
assert(BBT.resultsReportedRunId=='run-dedup-1')
BBT.onResults()
assert(getChannel('bbt_outbound'):getCount()==firstCount,'duplicate onResults emitted extra run events')
"#;
    execute(&format!(
        r#"
local BBT=(function()
{core}
end)()
{scenarios}
"#
    ));
}

#[test]
fn renderer_syncs_revamped_hud_combo_display_and_float32_accuracy() {
    let renderer = include_str!("../../mod/shared/bbt/renderer.lua");
    execute(&format!(
        r#"
local Renderer=(function()
{renderer}
end)()
Renderer.sourceScore={{
  hits=42,misses=1,barelies=2,combo=19,maxCombo=30,
  currentMaxHits=45,maxHits=100,mineHits=0,
}}
local target={{hits=40,misses=2,barelies=0,combo=5,maxCombo=10,currentMaxHits=42,maxHits=100,vfx={{comboDisplay=5}}}}
Renderer.applySourceScore(target)
assert(target.combo==19 and target.vfx.comboDisplay==19,'applySourceScore must sync topMiddle vfx.comboDisplay')

-- Verify float32 accuracy quantization recovery (e.g. 99.14 -> 99.13999938964844 in IEEE-754 float32).
local ffi = require('ffi')
local buf = ffi.new('uint8_t[48]')
ffi.cast('uint32_t*', buf)[0] = 1
ffi.cast('uint32_t*', buf + 4)[0] = 0
ffi.cast('float*', buf + 8)[0] = 99.14
ffi.cast('float*', buf + 12)[0] = -4.5
ffi.cast('uint32_t*', buf + 16)[0] = 99
ffi.cast('uint32_t*', buf + 36)[0] = 100
ffi.cast('uint32_t*', buf + 40)[0] = 100
local inputBuf = ffi.new('uint8_t[32]')
Renderer.active = true
Renderer.inputs = {{pointer = inputBuf}}
Renderer.scores = {{pointer = buf}}
Renderer.lastScoreSequence = 0
Renderer.update()
assert(Renderer.sourceAccuracy == 99.14, 'float32 99.14 must recover exact 99.14, got ' .. tostring(Renderer.sourceAccuracy))
assert(math.floor(Renderer.sourceAccuracy * 100) / 100 == 99.14, 'HUD math.floor must not truncate 99.14 to 99.13')
"#
    ));
}

#[test]
fn renderer_decodes_hex_utf8_stream_paths_and_writes_unicode_error_file() {
    let renderer = include_str!("../../mod/shared/bbt/renderer.lua");
    let root = std::env::temp_dir()
        .join(format!("bbt-lua-utf8-{}", rand::random::<u64>()))
        .join("用户-José-太郎");
    std::fs::create_dir_all(&root).unwrap();
    let frame_path = root.join("stream-A.bbtframe");
    let state_path = root.join("stream-A.bbtstate");
    let score_path = root.join("stream-A.bbtscore");
    let error_path = root.join("stream-A.bbterror");
    let frame_hex = hex::encode(frame_path.to_string_lossy().as_bytes());
    let state_hex = hex::encode(state_path.to_string_lossy().as_bytes());
    let score_hex = hex::encode(score_path.to_string_lossy().as_bytes());
    let error_hex = hex::encode(error_path.to_string_lossy().as_bytes());
    execute(&format!(
        r#"
local originalGetenv=os.getenv
os.getenv=function(name)
  if name=='BBT_RENDERER_STREAM' then return 'A' end
  if name=='BBT_RENDERER_FRAME_PATH' then return 'corrupted-acp-frame' end
  if name=='BBT_RENDERER_STATE_PATH' then return 'corrupted-acp-state' end
  if name=='BBT_RENDERER_SCORE_PATH' then return 'corrupted-acp-score' end
  if name=='BBT_RENDERER_ERROR_PATH' then return 'corrupted-acp-error' end
  if name=='BBT_RENDERER_FRAME_PATH_HEX' then return '{frame_hex}' end
  if name=='BBT_RENDERER_STATE_PATH_HEX' then return '{state_hex}' end
  if name=='BBT_RENDERER_SCORE_PATH_HEX' then return '{score_hex}' end
  if name=='BBT_RENDERER_ERROR_PATH_HEX' then return '{error_hex}' end
  return originalGetenv(name)
end
local Renderer=(function()
{renderer}
end)()
os.getenv=originalGetenv
assert(Renderer.active == true)
assert(Renderer.framePath == Renderer.decodeHexUtf8('{frame_hex}'))
assert(Renderer.statePath == Renderer.decodeHexUtf8('{state_hex}'))
assert(Renderer.scorePath == Renderer.decodeHexUtf8('{score_hex}'))
assert(Renderer.errorPath == Renderer.decodeHexUtf8('{error_hex}'))
Renderer.reportError('unicode error diagnostic')
"#
    ));
    assert_eq!(
        std::fs::read_to_string(&error_path).unwrap(),
        "unicode error diagnostic"
    );
    let _ = std::fs::remove_dir_all(root.parent().unwrap());
}

fn execute(source: &str) {
    let library_path = std::env::var_os("BBT_UI_FIXTURE")
        .or_else(|| std::env::var_os("BBT_GAME_FIXTURE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.test/Beatblock"))
        .join("lua51.dll");
    let wide = library_path
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let library = unsafe { LoadLibraryW(wide.as_ptr()) };
    assert!(!library.is_null(), "load {}", library_path.display());
    let new_state: LuaNewState = unsafe { symbol(library, b"luaL_newstate\0") };
    let open_libs: LuaOpenLibs = unsafe { symbol(library, b"luaL_openlibs\0") };
    let load_buffer: LuaLoadBuffer = unsafe { symbol(library, b"luaL_loadbuffer\0") };
    let pcall: LuaPCall = unsafe { symbol(library, b"lua_pcall\0") };
    let to_string: LuaToString = unsafe { symbol(library, b"lua_tolstring\0") };
    let close: LuaClose = unsafe { symbol(library, b"lua_close\0") };
    let lua = unsafe { new_state() };
    assert!(!lua.is_null());
    unsafe { open_libs(lua) };
    let name = b"@autoplay_renderer_test\0";
    let load = unsafe {
        load_buffer(
            lua,
            source.as_ptr().cast(),
            source.len(),
            name.as_ptr().cast(),
        )
    };
    if load != 0 {
        panic!(
            "autoplay renderer did not compile: {}",
            error(lua, to_string)
        );
    }
    let status = unsafe { pcall(lua, 0, 0, 0) };
    if status != 0 {
        panic!(
            "autoplay renderer scenario failed: {}",
            error(lua, to_string)
        );
    }
    unsafe {
        close(lua);
        FreeLibrary(library);
    }
}

fn error(lua: *mut c_void, to_string: LuaToString) -> String {
    unsafe {
        let pointer = to_string(lua, -1, std::ptr::null_mut());
        if pointer.is_null() {
            "unknown Lua error".into()
        } else {
            CStr::from_ptr(pointer).to_string_lossy().into_owned()
        }
    }
}

unsafe fn symbol<T>(library: *mut c_void, name: &[u8]) -> T {
    let pointer = unsafe { GetProcAddress(library, name.as_ptr()) };
    assert!(pointer.is_some(), "missing DLL symbol");
    unsafe { std::mem::transmute_copy(&pointer) }
}
