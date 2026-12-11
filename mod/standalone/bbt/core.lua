local BBT = {
  version = '0.3.1',
  protocolVersion = 3,
  testedBeatblockVersion = '1.9.2a',
  sequence = 0,
  runSequence = 0,
  snapshotTimer = 0,
  renderTimer = 0,
  keyframeTimer = 0,
  installedHooks = false,
  connected = false,
  companionConnected = false,
  disabled = false,
  context = { lobbyId = 'offline', runId = nil, playerName = 'Player', lobbyName = 'Offline practice' },
  scheduledStartTimeMs = nil,
  localChart = nil,
  chartVerified = false,
  selectingOnlineChart = false,
  chartSelectionMode = nil,
  chartSelectionPrevious = nil,
  lastError = nil,
  launching = false,
  clockSynchronized = false,
  wasInGame = false,
  wasRunReady = false,
  sessionActive = false,
  requestSequence = 0,
  hudEnabled = true,
  scoreDirty = false,
  resultsReportedRunId = nil,
}

local CLIENT_INSTANCE_ID = tostring(os.time())..'-'..tostring(math.random(100000,999999))
local DEFAULT_COMMAND_TIMEOUT_MS = 10000
local COMMAND_TIMEOUT_MS = {
  ['room.host_request'] = 12000,
  ['room.join_request'] = 20000,
  ['runtime.restart_request'] = 15000,
}
-- Ordered control/score traffic must remain bounded while the runtime is down.
-- At 512 small JSON frames the game retains a useful recovery window without
-- allowing a long offline session to consume unbounded process memory.
local MAX_ORDERED_OUTBOUND = 512
local MAX_STANDARD_OUTBOUND = 480
local MAX_INBOUND_PER_FRAME = 128
local RUN_LIFECYCLE_MESSAGES = {
  ['run.started'] = true,
  ['run.invalid'] = true,
  ['run.finished'] = true,
}
local COALESCED_CHANNELS = {
  ['render.sample'] = 'bbt_render_latest',
  ['render.keyframe'] = 'bbt_keyframe_latest',
  ['gameplay.snapshot'] = 'bbt_snapshot_latest',
  ['client.ping'] = 'bbt_heartbeat_latest',
}

local DEFAULT_ROOM_MODIFIERS = {
  rate=1.0, vfx='full', taps='default', sides='default', barelies='default', restartOn='none',
}
local MODIFIER_DOMAINS = {
  vfx={full=true,decreased=true,none=true},
  taps={default=true,lenient=true,strict=true,auto=true},
  sides={default=true,lenient=true,auto=true},
  barelies={default=true,lenient=true,strict=true},
  restartOn={none=true,miss=true,barely=true},
}

local function monotonicMs()
  return love and love.timer and math.floor(love.timer.getTime() * 1000) or 0
end

-- os.time has one-second resolution. Anchor it once to LÖVE's monotonic clock
-- so pre-handshake timestamps still advance in milliseconds.
local WALL_CLOCK_OFFSET_MS = os.time() * 1000 - monotonicMs()
local function nowMs()
  return WALL_CLOCK_OFFSET_MS + monotonicMs()
end

local function estimatedServerTimeMs()
  if BBT.clockSynchronized then return monotonicMs() + BBT.serverMonotonicOffsetMs end
  return nowMs()
end

local function sanitizeJsonValue(value, seen)
  local valueType = type(value)
  if valueType == 'number' then
    if value ~= value or value == math.huge or value == -math.huge then return 0 end
    return value
  elseif valueType == 'table' then
    seen = seen or {}
    if seen[value] then return nil end
    seen[value] = true
    local clean = {}
    for k, v in pairs(value) do
      if type(k) == 'string' or type(k) == 'number' then
        local sanitized = sanitizeJsonValue(v, seen)
        if sanitized ~= nil then clean[k] = sanitized end
      end
    end
    seen[value] = nil
    return clean
  elseif valueType == 'string' or valueType == 'boolean' then
    return value
  end
  return nil
end

local function encode(value)
  -- Beatblock's bundled rxi encoder appends a raw newline after every object,
  -- including nested payloads. Strings are escaped first, so stripping raw
  -- CR/LF here safely restores the protocol's one-envelope-per-line framing.
  local encoder = (json and json.encode) or (dpf and dpf.json and dpf.json.encode)
  if not encoder then return nil, 'Beatblock Online could not find the game JSON encoder' end
  local ok, encoded = pcall(encoder, sanitizeJsonValue(value))
  if not ok or type(encoded) ~= 'string' then
    return nil, 'Beatblock Online could not encode an IPC message: ' .. tostring(encoded)
  end
  return (encoded:gsub('[\r\n]', ''))
end

local function decode(value)
  if type(value) ~= 'string' or value == '' then return nil end
  local decoder = (json and json.decode) or (dpf and dpf.json and dpf.json.decode)
  if not decoder then return nil end
  local ok, decoded = pcall(decoder, value)
  if not ok or type(decoded) ~= 'table' then return nil end
  return decoded
end

local function accuracyFromCounts(maxHits, misses, barelies)
  maxHits = tonumber(maxHits) or 0
  if maxHits <= 0 then return 100 end
  misses = tonumber(misses) or 0
  barelies = tonumber(barelies) or 0
  local numQuarters = math.max(0, 4 * maxHits - 4 * misses - barelies)
  return math.floor((numQuarters * 10000) / (4 * maxHits)) / 100
end

local function accuracy(totals)
  return accuracyFromCounts(totals.currentMaxHits, totals.misses, totals.barelies)
end

local function resultsAccuracy(totals)
  -- Results uses the chart-wide maximum rather than the live HUD denominator.
  -- Keep the source keyframe identical to the player's native Results screen.
  return accuracyFromCounts(totals.maxHits, totals.misses, totals.barelies)
end

BBT.accuracy = accuracy
BBT.resultsAccuracy = resultsAccuracy

local function roomModifierPolicy(room)
  local raw=room and type(room.modifiers)=='table' and room.modifiers or {}
  local rate=tonumber(raw.rate) or DEFAULT_ROOM_MODIFIERS.rate
  local rounded=math.floor(rate*10+0.5)/10
  if rate<0.5 or rate>5 or math.abs(rate-rounded)>0.0001 then
    rate=DEFAULT_ROOM_MODIFIERS.rate
  else rate=rounded end
  local policy={rate=rate}
  for _,key in ipairs({'vfx','taps','sides','barelies','restartOn'}) do
    local value=raw[key]
    policy[key]=MODIFIER_DOMAINS[key][value] and value or DEFAULT_ROOM_MODIFIERS[key]
  end
  return policy
end

function BBT.roomModifierPolicy(room)
  return roomModifierPolicy(room)
end

local function writeAccessibilityModifiers(values)
  local target=BBT.modifierAccessibility
  if not target or not values then return end
  target.vfx=values.vfx
  target.taps=values.taps
  target.sides=values.sides
  target.barelies=values.barelies
end

function BBT.restoreRoomModifiers()
  if BBT.localModifierPreferences then writeAccessibilityModifiers(BBT.localModifierPreferences) end
  if sdfunc and BBT.modifierSaveWrapper and sdfunc.save==BBT.modifierSaveWrapper then
    sdfunc.save=BBT.originalModifierSave
  end
  BBT.modifierAccessibility=nil
  BBT.localModifierPreferences=nil
  BBT.enforcedRoomModifiers=nil
  BBT.modifierSaveWrapper=nil
  BBT.originalModifierSave=nil
end

function BBT.applyRoomModifiers(room)
  BBT.restoreRoomModifiers()
  local accessibility=savedata and savedata.options and savedata.options.accessibility
  if type(accessibility)~='table' or not sdfunc or type(sdfunc.save)~='function' then
    return nil,'Beatblock modifier settings are unavailable; the online chart was not started'
  end
  local policy=roomModifierPolicy(room)
  BBT.modifierAccessibility=accessibility
  BBT.localModifierPreferences={
    vfx=accessibility.vfx, taps=accessibility.taps,
    sides=accessibility.sides, barelies=accessibility.barelies,
  }
  BBT.enforcedRoomModifiers=policy
  BBT.originalModifierSave=sdfunc.save
  -- Beatblock saves while leaving Game and entering Results. Swap the player's
  -- own preferences back only for that call, then immediately restore the room
  -- policy; enforced values therefore remain visible but never reach disk.
  BBT.modifierSaveWrapper=function(...)
    local args={...}
    writeAccessibilityModifiers(BBT.localModifierPreferences)
    local ok,results=xpcall(function()
      return {BBT.originalModifierSave(unpack(args))}
    end,debug.traceback)
    if BBT.enforcedRoomModifiers then writeAccessibilityModifiers(BBT.enforcedRoomModifiers) end
    if not ok then error(results,0) end
    return unpack(results)
  end
  sdfunc.save=BBT.modifierSaveWrapper
  writeAccessibilityModifiers(policy)
  return policy
end

local function totals()
  local mineHits = 0
  if cs and type(cs.mineHits) == 'table' then for _ in pairs(cs.mineHits) do mineHits = mineHits + 1 end end
  return {
    hits = math.max(0, cs and cs.hits or 0),
    misses = math.max(0, cs and cs.misses or 0),
    barelies = math.max(0, cs and cs.barelies or 0),
    combo = math.max(0, cs and cs.combo or 0),
    maxCombo = math.max(0, cs and cs.maxCombo or 0),
    currentMaxHits = math.max(0, cs and cs.currentMaxHits or 0),
    maxHits = math.max(0, cs and cs.maxHits or 0),
    mineHits = mineHits,
  }
end

local function averageTapOffset()
  if not (cs and type(cs.tapTiming) == 'table') or #cs.tapTiming == 0 then return 0 end
  local sum = 0
  for _, value in ipairs(cs.tapTiming) do sum = sum + (tonumber(value) or 0) end
  return math.floor((sum / #cs.tapTiming) * 1000) / 1000
end

function BBT.send(kind, payload, critical)
  if BBT.disabled or not BBT.sessionActive then return end
  local message = {
    version = BBT.protocolVersion,
    type = kind,
    sequence = BBT.sequence,
    runTimeUs = math.floor((love and love.timer and love.timer.getTime() or 0) * 1000000),
    runId = BBT.context.runId,
    requestId = payload and payload.requestId or nil,
    payload = payload,
  }
  local encoded, encodeErr = encode(message)
  if not encoded then
    BBT.lastError = encodeErr or 'Beatblock Online could not encode an IPC message.'
    return false
  end
  BBT.sequence = BBT.sequence + 1
  local latestName=COALESCED_CHANNELS[kind]
  if latestName then
    -- Presentation/liveness telemetry is latest-value state. Replacing it keeps
    -- a disconnected runtime from accumulating minutes of obsolete samples.
    local latest=love.thread.getChannel(latestName)
    latest:clear()
    latest:push(encoded)
    return true
  end
  local outbound=love.thread.getChannel('bbt_outbound')
  local limit=(critical or RUN_LIFECYCLE_MESSAGES[kind]) and MAX_ORDERED_OUTBOUND
    or MAX_STANDARD_OUTBOUND
  if outbound:getCount()>=limit then
    BBT.lastError='Online IPC is overloaded; reconnect before continuing the race.'
    return false
  end
  outbound:push(encoded)
  return true
end

function BBT.command(kind, payload)
  if BBT.pendingRequestId and kind ~= 'runtime.session_end' then
    BBT.lastError = 'Please wait for the current Online action to finish.'
    return nil
  end
  BBT.lastError = nil
  payload = payload or {}
  BBT.requestSequence = BBT.requestSequence + 1
  local requestId = CLIENT_INSTANCE_ID .. '-' .. tostring(BBT.requestSequence)
  payload.requestId = requestId
  BBT.pendingRequestId = requestId
  BBT.pendingRequestKind = kind
  BBT.pendingRequestProgress = nil
  BBT.pendingRequestDeadlineMs = monotonicMs() + (COMMAND_TIMEOUT_MS[kind] or DEFAULT_COMMAND_TIMEOUT_MS)
  if not BBT.send(kind, payload) then
    BBT.pendingRequestId = nil
    BBT.pendingRequestKind = nil
    BBT.pendingRequestProgress = nil
    BBT.pendingRequestDeadlineMs = nil
    return nil
  end
  return requestId
end

-- Every command has exactly one terminal state. Centralizing cleanup prevents
-- a lost transport, timeout, or late reply from leaving Online permanently busy.
local function clearPendingRequest()
  BBT.pendingRequestId = nil
  BBT.pendingRequestKind = nil
  BBT.pendingRequestDeadlineMs = nil
  BBT.pendingRequestProgress = nil
end

local function ensureWin32ReadDecls(ffi)
  if BBT._win32ReadDecls ~= nil then return BBT._win32ReadDecls == true end
  if not ffi or ffi.os ~= 'Windows' then BBT._win32ReadDecls = false; return false end
  pcall(ffi.cdef, 'int MultiByteToWideChar(unsigned int, unsigned long, const char*, int, wchar_t*, int);')
  pcall(ffi.cdef, 'void* CreateFileW(const wchar_t*, unsigned long, unsigned long, void*, unsigned long, unsigned long, void*);')
  pcall(ffi.cdef, 'int ReadFile(void*, void*, unsigned long, unsigned long*, void*);')
  pcall(ffi.cdef, 'int CloseHandle(void*);')
  BBT._win32ReadDecls = true
  return true
end

local function utf8ToWide(ffi, value)
  if type(value) ~= 'string' then return nil end
  if #value == 0 then return ffi.new('wchar_t[1]') end
  local length = ffi.C.MultiByteToWideChar(65001, 0, value, #value, nil, 0)
  if length <= 0 then return nil end
  local result = ffi.new('wchar_t[?]', length + 1)
  if ffi.C.MultiByteToWideChar(65001, 0, value, #value, result, length) <= 0 then return nil end
  result[length] = 0
  return result
end

local function readFileBytes(path)
  if type(path) ~= 'string' or path == '' then return nil end
  local ffiOk, ffi = pcall(require, 'ffi')
  if ffiOk and ensureWin32ReadDecls(ffi) then
    local ok, bytes = pcall(function()
      local widePath = utf8ToWide(ffi, path)
      if not widePath then return nil end
      local handle = ffi.C.CreateFileW(widePath, 0x80000000, 7, nil, 3, 0x80, nil)
      if tonumber(ffi.cast('intptr_t', handle)) == -1 then return nil end
      local chunks = {}
      local buffer = ffi.new('uint8_t[65536]')
      local bytesRead = ffi.new('unsigned long[1]')
      local readOk = true
      while true do
        if ffi.C.ReadFile(handle, buffer, 65536, bytesRead, nil) == 0 then
          readOk = false
          break
        end
        local count = tonumber(bytesRead[0])
        if count == 0 then break end
        chunks[#chunks + 1] = ffi.string(buffer, count)
      end
      ffi.C.CloseHandle(handle)
      if not readOk then return nil end
      return table.concat(chunks)
    end)
    if ok and bytes ~= nil then return bytes end
  end
  local file = io.open(path, 'rb')
  local bytes = file and file:read('*a') or nil
  if file then file:close() end
  return bytes
end

local function unmountExternalChart()
  if not BBT.mountedChartPath then return end
  if love and love.filesystem then
    if love.filesystem.unmountFullPath then
      pcall(love.filesystem.unmountFullPath, BBT.mountedChartPath)
    elseif love.filesystem.unmount then
      pcall(love.filesystem.unmount, BBT.mountedChartPath)
    end
  end
  BBT.mountedChartPath = nil
  BBT.mountedChartPoint = nil
end

local function mountExternalChart(packagePath, hash)
  if type(packagePath) ~= 'string' or packagePath == '' then return nil end
  local safeId = type(hash) == 'string' and hash:gsub('[^%w_-]', '') or ''
  if safeId == '' then safeId = 'active' end
  local mountPoint = 'bbt_chart_cache/' .. safeId
  if BBT.mountedChartPath
    and (BBT.mountedChartPath ~= packagePath or BBT.mountedChartPoint ~= mountPoint) then
    unmountExternalChart()
  end
  if BBT.mountedChartPath == packagePath and BBT.mountedChartPoint == mountPoint then
    return mountPoint .. '/'
  end
  if not (love and love.filesystem) then return nil end
  local mounted = false
  if love.filesystem.mountFullPath then
    local ok, result = pcall(love.filesystem.mountFullPath, packagePath, mountPoint, 'read')
    mounted = ok and result == true
  end
  if not mounted and love.filesystem.mount then
    local ok, result = pcall(love.filesystem.mount, packagePath, mountPoint)
    mounted = ok and result == true
  end
  if not mounted then return nil end
  BBT.mountedChartPath = packagePath
  BBT.mountedChartPoint = mountPoint
  return mountPoint .. '/'
end

local function ensureTrailingSlash(path)
  if type(path) ~= 'string' or path == '' then return nil end
  if not path:match('[/\\]$') then return path .. '/' end
  return path
end

local function chartExistsInVfs(levelPath)
  if type(levelPath) ~= 'string' or levelPath == '' then return false end
  if not (love and love.filesystem and love.filesystem.getInfo) then return true end
  return love.filesystem.getInfo(levelPath .. 'manifest.json') ~= nil
    or love.filesystem.getInfo(levelPath .. 'level.json') ~= nil
end

local function resolveVariantInfo(levelPath, variant)
  if type(levelPath) ~= 'string' or levelPath == '' then return nil end
  if type(variant) ~= 'string' or variant == '' then return nil end
  if not (dpf and dpf.loadJson) then return nil end
  local loaded, manifest = pcall(dpf.loadJson, levelPath .. 'manifest.json')
  if loaded and type(manifest) == 'table' and type(manifest.variants) == 'table' then
    for _, candidate in ipairs(manifest.variants) do
      if type(candidate) == 'table'
        and string.lower(tostring(candidate.name or '')) == string.lower(variant) then
        return candidate
      end
    end
  end
  return nil
end

local function populateLocalChartFromRuntime(payload)
  if type(payload) ~= 'table' then return false, 'Missing verified chart details' end
  local locked = BBT.lastLobby and BBT.lastLobby.chart or nil
  local hash = payload.hash or payload.chartHash or (locked and locked.hash)
  local variant = payload.variant or (locked and locked.variant) or 'Default'
  local expectedHits = payload.expectedMaxHits or (locked and locked.expectedMaxHits)
  local songName = payload.songName or (locked and (locked.songName or locked.packageName)) or 'Unknown chart'
  local official = payload.official == true or (payload.official == nil and locked and locked.official == true)
  local diskPath = type(payload.path) == 'string' and payload.path ~= '' and payload.path or nil
  local virtualPath = type(payload.levelPath) == 'string' and payload.levelPath ~= '' and payload.levelPath or nil
  local resolvedLevelPath = nil
  if virtualPath then
    local candidate = ensureTrailingSlash(virtualPath)
    if official or chartExistsInVfs(candidate) then
      resolvedLevelPath = candidate
    end
  end
  if not resolvedLevelPath and diskPath then
    local mounted = mountExternalChart(diskPath, hash)
    if mounted and chartExistsInVfs(mounted) then
      resolvedLevelPath = mounted
    elseif mounted then
      unmountExternalChart()
    end
  end
  if not resolvedLevelPath then
    return false, 'Could not mount the verified chart package for Beatblock.'
  end
  if BBT.localChart
    and (BBT.localChart.levelPath == resolvedLevelPath or (diskPath and BBT.localChart.packagePath == diskPath))
    and BBT.localChart.variantName == variant
    and (not expectedHits or BBT.localChart.expectedMaxHits == expectedHits) then
    BBT.localChart.levelPath = resolvedLevelPath
    if diskPath then BBT.localChart.packagePath = diskPath end
    BBT.localChart.hash = hash
    if expectedHits then BBT.localChart.expectedMaxHits = expectedHits end
    if not BBT.localChart.variantInfo then
      BBT.localChart.variantInfo = resolveVariantInfo(resolvedLevelPath, variant)
    end
    return true
  end
  BBT.localChart = {
    levelPath = resolvedLevelPath,
    packagePath = diskPath,
    variantName = variant,
    variantInfo = resolveVariantInfo(resolvedLevelPath, variant),
    levelData = nil,
    soundData = {},
    songName = songName,
    expectedMaxHits = expectedHits,
    official = official == true,
    hash = hash,
  }
  return true
end

-- Every accepted chart selection owns a fresh launch/run lifecycle. Without
-- this boundary a completed chart can leave launching/wasRunReady set and
-- suppress the next hidden-renderer cohort and run.started publication.
function BBT.resetChartLaunchState()
  BBT.launching=false
  BBT.wasRunReady=false
  BBT.wasInGame=false
  BBT.context.runId=nil
  BBT.runSequence=0
  BBT.resultsReportedRunId=nil
  BBT.renderAnchorState=nil
end

local function clearRoomSessionState(keepLobby)
  if not keepLobby then BBT.lastLobby = nil end
  BBT.connected = false
  BBT.connectionStatus = 'offline'
  BBT.context.sessionId = nil
  BBT.context.lobbyId = 'offline'
  BBT.context.lobbyName = 'Offline practice'
  BBT.scheduledStartTimeMs = nil
  BBT.chartTransfer = nil
  BBT.localChart = nil
  BBT.chartVerified = false
  BBT.lastRank = nil
  BBT.resetChartLaunchState()
  unmountExternalChart()
end

-- The native engine is deliberately lazy: normal Beatblock menus never start it.
function BBT.startOnlineRuntime()
  if BBT.disabled or BBT.sessionActive or (BBTRenderer and BBTRenderer.active) then return end
  BBT.sessionActive = true
  BBT.companionConnected = false
  BBT.runtimeStarting = true
  BBT.scoreDirty = false
  BBT.chartTransfer = nil
  BBT.resetChartLaunchState()
  clearPendingRequest()
  local previousControl = BBT.ipcControlChannelName
  if previousControl then love.thread.getChannel(previousControl):push('stop') end
  BBT.ipcGeneration = (BBT.ipcGeneration or 0) + 1
  local generation = BBT.ipcGeneration
  local genChannel = love.thread.getChannel('bbt_ipc_generation')
  genChannel:clear(); genChannel:push(generation)
  if BBT.ipcThread and BBT.ipcThread.isRunning and BBT.ipcThread:isRunning() then
    if love and love.timer and love.timer.sleep then
      local deadline = monotonicMs() + 300
      while BBT.ipcThread:isRunning() and monotonicMs() < deadline do
        love.timer.sleep(0.005)
      end
    end
  end
  local controlName = 'bbt_ipc_control_' .. tostring(generation)
  BBT.ipcControlChannelName = controlName
  love.thread.getChannel(controlName):clear()
  love.thread.getChannel('bbt_ipc_control'):clear()
  love.thread.getChannel('bbt_outbound'):clear()
  love.thread.getChannel('bbt_inbound'):clear()
  for _,channelName in pairs(COALESCED_CHANNELS) do
    love.thread.getChannel(channelName):clear()
  end
  local threadPath = BBT.modPath .. '/bbt/ipc_thread.lua'
  -- Lovely's patch directory lives outside LÖVE's virtual filesystem. Read the
  -- worker once while entering Online, then hand LÖVE a FileData object so the
  -- gameplay loop never performs IPC or filesystem work.
  local source = readFileBytes(threadPath)
  local ok, thread = pcall(function()
    if not source then error('IPC worker is missing from the installed mod') end
    return love.thread.newThread(source)
  end)
  if ok then
    BBT.ipcThread = thread
    local pathChannel = love.thread.getChannel('bbt_mod_path')
    pathChannel:clear(); pathChannel:push(BBT.modPath)
    thread:start(BBT.modPath, generation)
    -- The Lua process is not a trust boundary. `version` is Beatblock's own
    -- menu label, including the bracketed upstream build token shown in the
    -- top-right corner. The runtime validates and normalizes that value before
    -- any room handshake, with a streamed game-content digest as its fallback.
    BBT.send('client.hello', {
      instanceId=CLIENT_INSTANCE_ID,
      clientVersion=BBT.version,
      gameVersion=type(version)=='string' and version or '',
      distribution=BBT.distribution,
      mods={},
    })
  else
    BBT.sessionActive = false
    BBT.lastError = 'Could not start the Beatblock Online runtime IPC: ' .. tostring(thread)
  end
end

function BBT.exitOnline()
  if not BBT.sessionActive then return end
  -- Shutdown control must not sit behind stale 60 Hz render samples. Ordered
  -- run journals are already persisted by the runtime; unsent UI telemetry is
  -- expendable once the user explicitly leaves Online.
  love.thread.getChannel('bbt_outbound'):clear()
  for _,channelName in pairs(COALESCED_CHANNELS) do
    love.thread.getChannel(channelName):clear()
  end
  BBT.command('runtime.session_end', {})
  clearPendingRequest()
  BBT.sessionActive = false
  BBT.companionConnected = false
  BBT.runtimeStarting = false
  BBT.scoreDirty = false
  clearRoomSessionState(false)
  if BBT.ipcControlChannelName then
    love.thread.getChannel(BBT.ipcControlChannelName):push('stop')
  end
  love.thread.getChannel('bbt_ipc_control'):push('stop')
end

function BBT.openInstaller()
  local path = readFileBytes(BBT.modPath .. '/installer-path.txt')
  if not path or path == '' then BBT.lastError = 'Installer maintenance copy is missing. Download BeatblockOnlineInstaller.exe again.'; return end
  path = path:gsub('[\r\n]+$', '')
  local ok, ffi = pcall(require, 'ffi')
  if not ok then BBT.lastError = 'Windows launcher is unavailable.'; return end
  -- `ffi.C` only resolves symbols from libraries this process already imported,
  -- and an unresolved symbol raises rather than returning nil. Load shell32
  -- explicitly and keep the declaration and dispatch inside one pcall so the
  -- repair screen reports a message instead of throwing out of the callback.
  local launched, result = pcall(function()
    ensureWin32ReadDecls(ffi)
    pcall(ffi.cdef, 'void* ShellExecuteW(void*, const wchar_t*, const wchar_t*, const wchar_t*, const wchar_t*, int);')
    local openWide = utf8ToWide(ffi, 'open')
    local pathWide = utf8ToWide(ffi, path)
    if not openWide or not pathWide then return 0 end
    local shell32 = ffi.load('shell32')
    return tonumber(ffi.cast('intptr_t', shell32.ShellExecuteW(nil, openWide, pathWide, nil, nil, 1)))
  end)
  if not launched or not result or result <= 32 then BBT.lastError = 'Windows could not open the installer maintenance copy.' end
end

-- Lovely's patch directory is outside LÖVE's virtual filesystem. Read visual
-- assets through normal I/O, then wrap the bytes in FileData for the renderer.
-- The cache prevents repeated menu visits from allocating duplicate textures.
function BBT.assetImage(relativePath)
  BBT.assetImages = BBT.assetImages or {}
  if BBT.assetImages[relativePath] ~= nil then
    return BBT.assetImages[relativePath] or nil
  end
  local bytes = readFileBytes(BBT.modPath .. '/' .. relativePath)
  if not bytes then
    BBT.assetImages[relativePath] = false
    if log then log('Beatblock Online asset is missing: '..relativePath, 'warning') end
    return nil
  end
  local ok, image = pcall(function()
    local data = love.filesystem.newFileData(bytes, relativePath)
    return love.graphics.newImage(data)
  end)
  BBT.assetImages[relativePath] = ok and image or false
  if not ok and log then log('Beatblock Online could not load asset '..relativePath..': '..tostring(image), 'warning') end
  return ok and image or nil
end

function BBT.currentPlayer()
  if not BBT.lastLobby or not BBT.lastLobby.participants then return nil end
  if BBT.context.sessionId ~= nil then
    for _, player in ipairs(BBT.lastLobby.participants) do
      if player.sessionId == BBT.context.sessionId then
        return player
      end
    end
    return nil
  end
  if BBT.context.playerName ~= nil then
    for _, player in ipairs(BBT.lastLobby.participants) do
      if player.displayName == BBT.context.playerName then
        return player
      end
    end
  end
  return nil
end

-- A runtime reconnect can deliver the authoritative room before the earlier
-- chart.verification/control ACK reaches Lua. Recover only when the local
-- participant is already verified for the same chart shape; this keeps a room
-- snapshot from blessing unrelated local chart bytes.
function BBT.applyRoomSnapshot(room)
  if type(room) ~= 'table' then return false end
  local previousChartHash = BBT.lastLobby and BBT.lastLobby.chart and BBT.lastLobby.chart.hash or nil
  BBT.lastLobby = room
  local connected = room.lifecycle ~= 'closed' and room.id ~= 'offline'
  BBT.connected = connected
  if not connected then
    clearRoomSessionState(true)
    return false
  end
  local player = BBT.currentPlayer()
  BBT.connectionStatus = player and player.sessionId == room.hostSessionId and 'hosting' or 'connected'
  if player then
    BBT.context.sessionId = player.sessionId
    if type(player.displayName) == 'string' and player.displayName ~= '' then
      BBT.context.playerName = player.displayName
    end
  end
  BBT.context.lobbyId = room.id or BBT.context.lobbyId
  BBT.context.lobbyName = room.name or BBT.context.lobbyName
  BBT.scheduledStartTimeMs = room.scheduledStartTimeMs
  if room.lifecycle ~= 'countdown' and room.lifecycle ~= 'playing' then
    BBT.launching = false
  end
  local chart = room.chart
  local nextChartHash = chart and chart.hash or nil
  if nextChartHash == nil
    or (previousChartHash ~= nil and nextChartHash ~= previousChartHash)
    or (BBT.chartTransfer and BBT.chartTransfer.chartHash and BBT.chartTransfer.chartHash ~= nextChartHash) then
    BBT.chartTransfer = nil
  end
  local localChart = BBT.localChart
  if chart then
    local identityMatches = false
    if localChart and localChart.levelPath ~= nil then
      if localChart.hash ~= nil then
        identityMatches = localChart.hash == chart.hash
      elseif localChart.official == chart.official then
        if chart.official then
          identityMatches = localChart.levelPath == chart.packageName
        else
          local packagePath = localChart.packagePath and localChart.packagePath:gsub('[\\/]+$', '')
          local packageName = packagePath and packagePath:match('([^\\/]+)$')
          identityMatches = packageName == chart.packageName and localChart.songName == chart.songName
        end
      end
    end
    local metadataMatches = identityMatches
      and localChart.variantName == chart.variant
      and localChart.expectedMaxHits == chart.expectedMaxHits
      and (localChart.hash == nil or localChart.hash == chart.hash)
    if metadataMatches and localChart.hash == nil and player and player.verified == true then
      localChart.hash = chart.hash
    end
    BBT.chartVerified = metadataMatches == true
      and localChart.hash == chart.hash
      and player ~= nil and player.verified == true
  else
    BBT.chartVerified = false
    if BBT.pendingRequestKind ~= 'room.chart_select_request'
      and BBT.pendingRequestKind ~= 'room.official_chart_select' then
      BBT.localChart = nil
    end
  end
  if room.participants and BBT.context.sessionId ~= nil then
    for _, participant in ipairs(room.participants) do
      if participant.sessionId == BBT.context.sessionId then
        BBT.lastRank = participant.rank or BBT.lastRank
        break
      end
    end
  end
  return BBT.chartVerified
end

function BBT.isOrganizer()
  return BBT.lastLobby and BBT.lastLobby.hostSessionId and BBT.currentPlayer()
    and BBT.lastLobby.hostSessionId == BBT.currentPlayer().sessionId
end

function BBT.openChartSelect(mode)
  if BBT.pendingRequestId then
    BBT.lastError = 'Wait for the current Online action before selecting a chart.'
    return
  end
  BBT.selectingOnlineChart = true
  BBT.chartSelectionMode = mode or 'verify'
  local hasActiveRoomChart = BBT.lastLobby ~= nil and BBT.lastLobby.chart ~= nil
  BBT.chartSelectionPrevious = (BBT.chartSelectionMode == 'setlist' and hasActiveRoomChart) and {
    chart = BBT.localChart,
    verified = BBT.chartVerified,
  } or nil
  local previous = cs
  local menuMusicManager = previous and previous.menuMusicManager
  cs = bs.load('SongSelect')
  if previous and previous.leave then previous:leave() end
  if menuMusicManager then menuMusicManager:clearOnBeatHooks() end
  cs.menuMusicManager = menuMusicManager
  cs.topDirectory = 'Custom Levels/'
  cs.allowEditor = false
  cs.bbtOnlineSelection = true
  cs:init()
end

local expectedMaxHits

local function chartPreloadReady(levelData, soundData)
  if not levelData or not levelData.events then return false end
  for _, event in ipairs(levelData.events) do
    if event.type == 'play' then return soundData ~= nil and soundData ~= false end
  end
  return true
end

function BBT.openOfficialSelect(mode)
  if BBT.pendingRequestId then
    BBT.lastError = 'Wait for the current Online action before selecting a chart.'
    return
  end
  -- Freeplay's SongSelect owns one coherent chart/audio preload pair. Atom
  -- Map's asynchronous quark state cannot be transferred safely into an
  -- independently scheduled online launch.
  BBT.selectingOnlineChart = true
  BBT.selectingOfficialChart = true
  BBT.chartSelectionMode = mode or 'verify'
  local hasActiveRoomChart = BBT.lastLobby ~= nil and BBT.lastLobby.chart ~= nil
  BBT.chartSelectionPrevious = (BBT.chartSelectionMode == 'setlist' and hasActiveRoomChart) and {
    chart = BBT.localChart,
    verified = BBT.chartVerified,
  } or nil
  local previous = cs
  local music = previous and previous.menuMusicManager
  cs = bs.load('SongSelect')
  if previous and previous.leave then previous:leave() end
  if music then music:clearOnBeatHooks() end
  cs.menuMusicManager = music
  cs.topDirectory = 'levels/Songwheel/'
  cs.allowEditor = false
  cs.bbtOnlineSelection = true
  cs:init()
end

-- SongSelect normally returns to the main menu. Online selection owns the
-- state, so success and cancellation return to the originating workspace.
local function chartSelectionReturnWorkspace(mode)
  return (mode == 'host' or mode == 'setlist') and 'setlist' or 'room'
end

local function returnFromChartSelector(selector, returnWorkspace)
  local music = selector and selector.menuMusicManager
  if selector and selector.source then selector.source:stop(); selector.source = nil end
  if selector and selector.resetLevelPreload then pcall(selector.resetLevelPreload, selector) end
  if selector and selector.deletePlayer then pcall(selector.deletePlayer, selector) end
  if music then music:clearOnBeatHooks(); music:forceUnmute() end
  cs = bs.load('Online')
  cs.menuMusicManager = music
  -- Re-enter the workspace that launched Song Select. Adding another setlist
  -- chart should be a continuous workflow, not an implicit navigation reset.
  cs:init({workspace=returnWorkspace or 'room'})
end

function BBT.cancelChartSelection(selector)
  if not BBT.selectingOnlineChart and not BBT.selectingOfficialChart then return false end
  local returnWorkspace = chartSelectionReturnWorkspace(BBT.chartSelectionMode)
  BBT.selectingOnlineChart = false
  BBT.selectingOfficialChart = false
  BBT.chartSelectionMode = nil
  BBT.chartSelectionPrevious = nil
  returnFromChartSelector(selector, returnWorkspace)
  return true
end

local function selectedPackagePath(levelPath)
  -- SongSelect accepts both manifest-based charts and legacy level.json
  -- packages. Resolve the same file that made the row selectable, and keep the
  -- UTF-8 virtual path untouched when joining it to the physical mount root.
  local real
  for _, metadata in ipairs({'manifest.json', 'level.json'}) do
    real = love.filesystem.getRealDirectory(levelPath .. metadata)
    if real then break end
  end
  if not real then return nil end
  if string.lower(string.sub(real, -4)) == '.zip' then return real end
  local finalCharacter = string.sub(real, -1)
  local separator = (finalCharacter == '/' or finalCharacter == '\\') and '' or '/'
  return real .. separator .. levelPath
end

expectedMaxHits = function(levelData)
  if not levelData or not levelData.events or not Event or not Event.hitCount then return nil end
  local total, mineBeats = 0, {}
  for _, event in ipairs(levelData.events) do
    if event.type == 'mine' then
      if not mineBeats[event.time] then mineBeats[event.time] = true; total = total + 1 end
    elseif event.type == 'mineHold' then
      local beat = (event.time or 0) + (event.duration or 0)
      if not mineBeats[beat] then mineBeats[beat] = true; total = total + 1 end
    elseif Event.hitCount[event.type] then
      local ok, count = pcall(Event.hitCount[event.type], event)
      if ok and type(count) == 'number' then total = total + count end
    end
  end
  return math.floor(total)
end

function BBT.onChartSelected(selector, levelPath, variantName)
  local item = selector.menuItems and selector.menuItems[selector.selection]
  if not item then
    BBT.cancelChartSelection(selector)
    BBT.lastError = 'Beatblock did not expose the selected chart'
    return
  end
  local officialSelection = BBT.selectingOfficialChart
  local selectionMode = BBT.chartSelectionMode
  local previousSelection = BBT.chartSelectionPrevious
  -- The selected row is authoritative. Using its filename avoids deriving a
  -- package path from the rendered/localized song title, which may contain
  -- punctuation or multi-byte UTF-8 characters.
  levelPath = type(item.filename) == 'string' and item.filename or levelPath
  local variantInfo = selector.getVariantInfo and selector:getVariantInfo(item, variantName) or nil
  local packagePath = not officialSelection and selectedPackagePath(levelPath) or nil
  BBT.localChart = {
    levelPath = levelPath,
    packagePath = packagePath,
    variantName = variantName or 'Default',
    variantInfo = variantInfo,
    levelData = selector.levelData,
    soundData = selector.preloadSoundData,
    songName = (item.rawMetadata and item.rawMetadata.songName) or item.name or 'Unknown chart',
    expectedMaxHits = expectedMaxHits(selector.levelData),
    official = officialSelection,
  }
  BBT.chartVerified = false
  BBT.selectingOnlineChart = false
  BBT.selectingOfficialChart = false
  if selectionMode ~= 'setlist' or not (previousSelection and previousSelection.chart) then
    BBT.resetChartLaunchState()
  end
  local selectionError
  local preloadReady = chartPreloadReady(BBT.localChart.levelData, BBT.localChart.soundData)
  if officialSelection and preloadReady and BBT.localChart.expectedMaxHits and BBT.localChart.expectedMaxHits > 0 then
    BBT.command((selectionMode == 'host' or selectionMode == 'single' or selectionMode == 'setlist') and 'room.official_chart_select' or 'room.official_chart_verify', {
      chartId = levelPath,
      songName = BBT.localChart.songName,
      variant = BBT.localChart.variantName,
      expectedMaxHits = BBT.localChart.expectedMaxHits,
      appendToSetlist = selectionMode == 'setlist',
    })
  elseif packagePath and preloadReady and BBT.localChart.expectedMaxHits and BBT.localChart.expectedMaxHits > 0 then
    BBT.command((selectionMode == 'host' or selectionMode == 'single' or selectionMode == 'setlist') and 'room.chart_select_request' or 'room.chart_verify_request', {
      path = packagePath,
      levelPath = levelPath,
      songName = BBT.localChart.songName,
      variant = BBT.localChart.variantName,
      expectedMaxHits = BBT.localChart.expectedMaxHits,
      appendToSetlist = selectionMode == 'setlist',
    })
  elseif (officialSelection or packagePath) and not preloadReady then
    selectionError = 'Chart audio is still loading; wait for the Freeplay preview and select it again'
  elseif officialSelection or packagePath then
    selectionError = 'Chart notes were not preloaded; wait for the Freeplay preview and select it again'
  else
    selectionError = 'Could not resolve the selected level package on disk'
  end
  if selectionMode == 'setlist' and previousSelection and previousSelection.chart
    and BBT.lastLobby and BBT.lastLobby.chart ~= nil then
    BBT.localChart = previousSelection.chart
    BBT.chartVerified = previousSelection.verified
  end
  BBT.chartSelectionMode = nil
  BBT.chartSelectionPrevious = nil
  returnFromChartSelector(selector, chartSelectionReturnWorkspace(selectionMode))
  if selectionError then BBT.lastError = selectionError end
end

function BBT.maybeLaunchScheduledChart()
  if BBT.launching or not BBT.lastLobby or BBT.lastLobby.lifecycle ~= 'countdown' then return false end
  local me = BBT.currentPlayer()
  if not me or not me.admitted or me.role == 'spectator' then return false end
  if not BBT.localChart or not BBT.chartVerified or not BBT.scheduledStartTimeMs then return false end
  if estimatedServerTimeMs() < BBT.scheduledStartTimeMs - 3500 then return false end
  local modifierPolicy,modifierError=BBT.applyRoomModifiers(BBT.lastLobby)
  if not modifierPolicy then BBT.lastError=modifierError; return false end
  BBT.launching = true
  cLevel = BBT.localChart.levelPath
  returnData = { state = 'Online', vars = {} }
  local previous = cs
  cs = bs.load('Game')
  -- Online owns the menu manager and may retain a selector preview source.
  -- Stop both before Game init so intro/menu audio cannot leak into the chart.
  if previous and previous.source then
    pcall(previous.source.stop, previous.source)
    previous.source = nil
  end
  if previous and previous.menuMusicManager then
    previous.menuMusicManager:clearOnBeatHooks()
    previous.menuMusicManager:stop()
  end
  if GameManager and GameManager.transferStateData and previous then
    GameManager:transferStateData(cs, previous)
  end
  -- Rate and restart live on the Game state rather than savedata. Assign them
  -- after native transfer so stale selector values cannot replace room policy.
  cs.rateMod=modifierPolicy.rate
  cs.restartOn=modifierPolicy.restartOn
  if previous and previous.leave then previous:leave() end
  cs:init(BBT.localChart.levelPath, BBT.localChart.variantInfo, BBT.localChart.levelData, BBT.localChart.soundData)
  return true
end

function BBT.init(distribution, modPath)
  if _G.BBT_ACTIVE_DISTRIBUTION and _G.BBT_ACTIVE_DISTRIBUTION ~= distribution then
    BBT.disabled = true
    if log then log('Both Beatblock Online packages are installed. Remove one package before playing.', 'warning') end
    return BBT
  end
  _G.BBT_ACTIVE_DISTRIBUTION = distribution
  BBT.distribution = distribution
  BBT.modPath = modPath
  -- Autoplay is intentionally audio-only and has no frame ring. Loading the
  -- renderer solely from FRAME_PATH silently skipped its entire bootstrap,
  -- leaving OBS with no stable window or audio-producing child to capture.
  if os.getenv('BBT_RENDERER_FRAME_PATH')
    or os.getenv('BBT_RENDERER_AUTOPLAY') == '1' then
    local rendererOk, renderer = pcall(require, 'bbt.renderer')
    if rendererOk then renderer.init() end
  end
  BBT.context.runId = 'run_' .. tostring(os.time()) .. '_' .. tostring(math.random(100000, 999999))
  if bs and bs.states and not bs.states.Online then
    local ok, factory = pcall(require, 'bbt.online_state')
    if ok then bs.states.Online = factory end
  end
  if BBTRenderer and BBTRenderer.active then return BBT end
  return BBT
end

-- Score keyframes are source-authored renderer state. The runtime aligns them
-- to the same delayed motion sample used by each OBS slot, so hidden replays do
-- not substitute their own accuracy or Results totals.
local function emitRenderKeyframe(current, results, forceScore, scoreMax)
  current = current or totals()
  if forceScore then
    local forcedMax = tonumber(scoreMax) or 100
    current.maxHits = forcedMax
    current.currentMaxHits = forcedMax
    current.misses = math.max(0, forcedMax - tonumber(forceScore))
    current.barelies = 0
  elseif results and current.maxHits == 0 then
    -- Match Game:goToResults' zero-note guard before the hidden child enters
    -- Results from this source-authored state.
    current.maxHits = 1
  end
  BBT.send('render.keyframe', {
    beat = cs and cs.cBeat or 0,
    paddleAngle = cs and cs.p and cs.p.angle or 0,
    totals = current,
    accuracy = results and resultsAccuracy(current) or accuracy(current),
    averageOffset = averageTapOffset(),
    activeNotes = cs and cs.notes and #cs.notes or 0,
    results = results == true,
  })
end

local function emitScoreDelta(critical, current)
  current = current or totals()
  local songTimeMs = 0
  if cs and cs.source and cs.source.tell then
    local ok, value = pcall(cs.source.tell, cs.source)
    if ok and type(value) == 'number' then songTimeMs = math.floor(value * 1000) end
  end
  local sent=BBT.send('run.score_delta', {
    lobbyId = BBT.context.lobbyId,
    runId = BBT.context.runId,
    runSequence = BBT.runSequence,
    progress = current.maxHits > 0 and math.min(1, current.currentMaxHits / current.maxHits) or 0,
    beat = cs and cs.cBeat or 0,
    songTimeMs = songTimeMs,
    totals = current,
  },critical)
  -- Score totals are cumulative, so a locally rejected queue write can be
  -- recovered by the next update. Only number messages that actually entered
  -- the ordered IPC queue; otherwise one overload creates a false sequence-gap
  -- INVALID result even though no transmitted event was lost in transit.
  if sent then BBT.runSequence = BBT.runSequence + 1 end
  -- OBS is presentation state, so publish its latest source-authored score even
  -- if the ordered scoring queue is temporarily full. The coalesced keyframe
  -- cannot create a validation sequence gap and will be replaced on retry.
  emitRenderKeyframe(current, false)
  return sent
end

local function flushScoreDelta(critical)
  if not BBT.scoreDirty then return true end
  if not emitScoreDelta(critical) then return false end
  BBT.scoreDirty=false
  return true
end

function BBT.installHooks()
  if BBT.installedHooks or not GameManager then return end
  local addToScore = GameManager.addToScore
  local handleMiss = GameManager.handleMiss
  local addMineToTotal = GameManager.addMineToTotal
  local getTapInputs = GameManager.getTapInputs
  local updateTaps = GameManager.updateTaps
  if not addToScore or not handleMiss or not addMineToTotal then return end
  GameManager.addToScore = function(self, ...)
    local before = totals()
    local result = { addToScore(self, ...) }
    local after = totals()
    if after.hits ~= before.hits or after.barelies ~= before.barelies or after.currentMaxHits ~= before.currentMaxHits then BBT.scoreDirty=true end
    return unpack(result)
  end
  GameManager.handleMiss = function(self, ...)
    local before = totals()
    local result = { handleMiss(self, ...) }
    if totals().misses ~= before.misses then BBT.scoreDirty=true end
    return unpack(result)
  end
  GameManager.addMineToTotal = function(self, ...)
    local before = totals()
    local result = { addMineToTotal(self, ...) }
    if totals().currentMaxHits ~= before.currentMaxHits then BBT.scoreDirty=true end
    return unpack(result)
  end
  if getTapInputs then
    GameManager.getTapInputs = function(self, ...)
      if BBTRenderer and BBTRenderer.active then return BBTRenderer.tapInputs() end
      local pressed, released = getTapInputs(self, ...)
      if pressed or released then
        local beat = cs and cs.cBeat or 0
        local offset = savedata and savedata.options and savedata.options.game
          and tonumber(savedata.options.game.inputOffset) or 0
        local judgementBeat = beat
        -- LadybugManager calls this native method with dot syntax and no
        -- receiver. Preserve that valid call shape while using the active game
        -- manager for the optional offset conversion.
        local manager = self or (cs and cs.gm)
        if manager and manager.msToBeat then
          judgementBeat = beat - manager:msToBeat(offset)
        end
        -- Keep the exact native edge and its already offset-adjusted judgement
        -- position. The renderer must not reinterpret it using the host save.
        BBT.send('input.tap', {
          pressed = pressed == true, released = released == true,
          beat = beat, judgementBeat = judgementBeat,
        })
      end
      return pressed, released
    end
  end
  if updateTaps then
    GameManager.updateTaps = function(self, ...)
      if not (BBTRenderer and BBTRenderer.active) then return updateTaps(self, ...) end
      local args = {...}
      local event = BBTRenderer.beginTapJudgement()
      local gameOptions = savedata and savedata.options and savedata.options.game
      local originalOffset = gameOptions and gameOptions.inputOffset
      local originalBeat = cs and cs.cBeat
      -- Reliable edges carry a source-side judgement beat. A raw 60 Hz edge
      -- fallback instead uses the source player's input offset while the native
      -- tap code runs. Either path preserves Beatblock's own scoring effects.
      if gameOptions then
        gameOptions.inputOffset = event and event.judgementBeat and 0
          or BBTRenderer.inputOffsetMs
      end
      if event and event.judgementBeat and cs then cs.cBeat = event.judgementBeat end
      local success, result = xpcall(function()
        return {updateTaps(self, unpack(args))}
      end, debug.traceback)
      if cs and originalBeat ~= nil then cs.cBeat = originalBeat end
      if gameOptions then gameOptions.inputOffset = originalOffset end
      BBTRenderer.endTapJudgement()
      if not success then error(result, 0) end
      return unpack(result)
    end
  end
  BBT.installedHooks = true
end

function BBT.invalidate(reason, dnf)
  BBT.send('run.invalid', { lobbyId = BBT.context.lobbyId, runId = BBT.context.runId, reason = reason, dnf = dnf == true })
end

-- Beatblock routes every gameplay pause input through pauseGame. Blocking at
-- that boundary prevents Escape or a controller from stopping an online chart
-- without changing native pause behavior for offline practice.
function BBT.shouldBlockPause()
  return BBT.context.lobbyId ~= 'offline'
end

function BBT.shouldBlockRetry()
  return BBT.context.lobbyId ~= 'offline'
    and (not BBT.lastLobby or BBT.lastLobby.validityChecksEnabled ~= false)
end

function BBT.onRetry()
  flushScoreDelta(true)
  BBT.invalidate('A retry started during a competitive run', false)
  -- restartLevel swaps in a fresh Game after this hook. Arm the normal
  -- run-ready detector so that attempt receives its own ID and sequence space.
  BBT.context.runId=nil
  BBT.runSequence=0
  BBT.wasRunReady=false
  BBT.scoreDirty=false
end
function BBT.onQuit()
  flushScoreDelta(true)
  BBT.invalidate('Player quit the run', true)
  BBT.send('run.finished', { lobbyId = BBT.context.lobbyId, runId = BBT.context.runId, quit = true })
  BBT.resetChartLaunchState()
end
local function resultsTotals(forceScore, scoreMax)
  local current = totals()
  if forceScore ~= nil then
    local finalMax = tonumber(scoreMax) or 100
    current.maxHits = finalMax
    current.misses = math.max(0, finalMax - (tonumber(forceScore) or 0))
    current.barelies = 0
  elseif current.maxHits == 0 then
    -- Match Game:goToResults' zero-note guard.
    current.maxHits = 1
  end

  -- Show Results sets exitingLevel during GameManager's event pass. When it
  -- shares a frame with the last tap, Beatblock skips updateTaps and derives
  -- Results from maxHits and penalties anyway. Publish the same terminal
  -- interpretation instead of leaving the host on the previous live divisor.
  current.currentMaxHits = current.maxHits
  current.hits = math.max(current.hits, math.max(0, current.maxHits - current.misses))
  return current
end
function BBT.onResults(forceScore, scoreMax)
  local resultRunId = BBT.context.runId or false
  if BBT.resultsReportedRunId == resultRunId then return end
  -- Results is a terminal scoring boundary even when the final gameplay frame
  -- made no hooked mutation. Always queue this snapshot before run.finished.
  local final = resultsTotals(forceScore, scoreMax)
  if emitScoreDelta(true, final) then BBT.scoreDirty=false end
  emitRenderKeyframe(final, true, forceScore, scoreMax)
  if BBT.send('run.finished', { lobbyId = BBT.context.lobbyId, runId = BBT.context.runId }) then
    -- Lovely enters this hook before Beatblock's native `self.results` guard.
    -- Remember a successful terminal publication so duplicate Show Results
    -- events cannot emit another score mutation or completion for this run.
    BBT.resultsReportedRunId = resultRunId
  end
end

function BBT.shouldHoldStart()
  if not BBT.scheduledStartTimeMs then return false end
  return estimatedServerTimeMs() < BBT.scheduledStartTimeMs
end

local function handleCommand(raw)
  local message = decode(raw)
  if type(message) ~= 'table' or type(message.payload) ~= 'table' then return end
  if message.version ~= BBT.protocolVersion then
    BBT.lastError = 'Incompatible runtime protocol. Re-run the Beatblock Online installer.'
    return
  end
  BBT.runtimeLastSeenMs = monotonicMs()
  if message.type ~= 'runtime.launch_status' and message.type ~= 'runtime.error' and message.type ~= 'runtime.disconnected' then
    BBT.companionConnected = true
    BBT.runtimeStarting = false
  end
  if message.type == 'room.context' or message.type == 'lobby.context' then
    BBT.context.lobbyId = message.payload.lobbyId or BBT.context.lobbyId
    BBT.context.lobbyName = message.payload.lobbyName or BBT.context.lobbyName
    BBT.context.playerName = message.payload.playerName or BBT.context.playerName
    BBT.context.userId = message.payload.userId or BBT.context.userId
  elseif message.type == 'runtime.ready' then
    BBT.context.playerName = message.payload.displayName or BBT.context.playerName
    BBT.context.sessionId = message.payload.sessionId or BBT.context.sessionId
    BBT.context.role = message.payload.role or BBT.context.role
    BBT.companionConnected = true
    BBT.connectionStatus = message.payload.connection or 'offline'
    BBT.connected = BBT.connectionStatus == 'hosting' or BBT.connectionStatus == 'connected'
    BBT.runtimeStarting = false
    BBT.runtimeLaunchStatus = nil
    if not BBT.connected then
      clearRoomSessionState(false)
    end
    if message.payload.runtimeTimeMs then
      BBT.serverMonotonicOffsetMs = message.payload.runtimeTimeMs - monotonicMs()
      BBT.clockSynchronized = true
      BBT.clockRoundTripMs = 0
    end
    BBT.send('runtime.snapshot_request', {})
  elseif message.type == 'room.start_scheduled' or message.type == 'lobby.start_scheduled' then
    if message.payload.runtimeTimeMs then
      BBT.serverMonotonicOffsetMs = message.payload.runtimeTimeMs - monotonicMs()
      BBT.clockSynchronized = true
    end
    BBT.scheduledStartTimeMs = message.payload.serverStartTimeMs
  elseif message.type == 'room.snapshot' or message.type == 'lobby.snapshot' then
    BBT.applyRoomSnapshot(message.payload)
  elseif message.type == 'chart.verification' then
    if message.payload.automatic == true then
      if message.payload.verified == true then
        local ok, err = populateLocalChartFromRuntime(message.payload)
        if ok then
          BBT.chartVerified = true
        else
          BBT.chartVerified = false
          BBT.lastError = err or 'Could not mount the auto-matched chart package'
          BBT.send('chart.status', { verified = false, reason = BBT.lastError })
        end
      else
        BBT.chartVerified = false
        BBT.lastError = message.payload.reason or 'Chart verification failed'
      end
    else
      local verified = message.payload.verified == true
      local localChart = BBT.localChart
      local pathMatches = localChart ~= nil
      if pathMatches then
        if type(message.payload.chartId) == 'string' and message.payload.chartId ~= '' then
          pathMatches = localChart.official == true and localChart.levelPath == message.payload.chartId
        elseif type(message.payload.levelPath) == 'string' and message.payload.levelPath ~= '' then
          pathMatches = localChart.levelPath == message.payload.levelPath
        elseif type(message.payload.path) == 'string' and message.payload.path ~= '' then
          pathMatches = localChart.packagePath == message.payload.path
        end
        if pathMatches and type(message.payload.variant) == 'string' and message.payload.variant ~= '' then
          pathMatches = localChart.variantName == message.payload.variant
        end
      end
      if pathMatches then
        localChart.hash = message.payload.hash
        BBT.chartVerified = verified
      else
        BBT.chartVerified = false
      end
      if not BBT.chartVerified then
        BBT.lastError = message.payload.reason or 'Chart verification failed'
      end
    end
  elseif message.type == 'runtime.snapshot' then
    BBT.runtimeSnapshot = message.payload
    if message.payload.autoplayAudio ~= nil then
      BBT.autoplayAudio = message.payload.autoplayAudio
    end
    BBT.renderers = message.payload.renderers or {}
    BBT.broadcastPlan = message.payload.broadcastPlan or BBT.broadcastPlan
    BBT.commentatorStatuses = message.payload.commentatorStatuses or {}
    BBT.mirrorEnabled = message.payload.mirrorEnabled == true
    BBT.history = message.payload.history or {}
    BBT.settings = message.payload.settings or BBT.settings
    local snapshotConnection = message.payload.connection
    BBT.context.sessionId = message.payload.sessionId or BBT.context.sessionId
    if BBT.settings and type(BBT.settings.displayName) == 'string' and BBT.settings.displayName ~= '' then
      BBT.context.playerName = BBT.settings.displayName
    end
    if message.payload.room then BBT.applyRoomSnapshot(message.payload.room) end
    if snapshotConnection == 'reconnecting' then
      BBT.connectionStatus = 'reconnecting'
      BBT.connected = false
    elseif snapshotConnection == 'offline' then
      clearRoomSessionState(true)
    else
      if snapshotConnection then BBT.connectionStatus = snapshotConnection end
      BBT.connected = (BBT.connectionStatus == 'hosting' or BBT.connectionStatus == 'connected')
        and (not BBT.lastLobby or (BBT.lastLobby.lifecycle ~= 'closed' and BBT.lastLobby.id ~= 'offline'))
      if not BBT.connected then
        clearRoomSessionState(true)
      end
    end
    if BBT.settings and BBT.settings.hudEnabled ~= nil then BBT.hudEnabled = BBT.settings.hudEnabled == true end
    BBT.diagnostics = message.payload.diagnostics or BBT.diagnostics
  elseif message.type == 'runtime.heartbeat' then
    BBT.runtimeLastSeenMs = monotonicMs()
  elseif message.type == 'renderer.snapshot' then
    BBT.renderers = message.payload.renderers or BBT.renderers
    if message.payload.autoplayAudio ~= nil then
      BBT.autoplayAudio = message.payload.autoplayAudio
      BBT.runtimeSnapshot = BBT.runtimeSnapshot or {}
      BBT.runtimeSnapshot.autoplayAudio = message.payload.autoplayAudio
    end
    BBT.diagnostics = BBT.diagnostics or {}
    BBT.diagnostics.rendererBudgetWarning = message.payload.budgetWarning
  elseif message.type == 'broadcast.plan' then
    if not BBT.broadcastPlan or (message.payload.revision or 0) > (BBT.broadcastPlan.revision or 0) then
      BBT.broadcastPlan = message.payload
    end
  elseif message.type == 'broadcast.revoked' then
    BBT.mirrorEnabled = false
  elseif message.type == 'chart.transfer_offer' then
    BBT.chartTransfer = {
      state = message.payload.containsExecutableContent and 'consent' or 'offer',
      requestId = message.payload.requestId,
      chartHash = message.payload.chartHash,
      name = message.payload.name,
      size = message.payload.size,
      containsExecutableContent = message.payload.containsExecutableContent == true,
    }
  elseif message.type == 'chart.transfer_progress' then
    BBT.chartTransfer = BBT.chartTransfer or {}
    BBT.chartTransfer.state = 'progress'
    BBT.chartTransfer.percent = message.payload.percent or 0
    BBT.chartTransfer.requestId = message.payload.requestId
  elseif message.type == 'chart.transfer_complete' then
    BBT.chartTransfer = {state='complete',requestId=message.payload.requestId,chartHash=message.payload.chartHash}
    local ok, err = populateLocalChartFromRuntime({
      hash = message.payload.chartHash or message.payload.hash,
      path = message.payload.path,
      levelPath = message.payload.levelPath,
      variant = message.payload.variant,
      expectedMaxHits = message.payload.expectedMaxHits,
      songName = message.payload.songName,
      official = false,
    })
    if ok then
      BBT.chartVerified = true
    else
      BBT.chartVerified = false
      BBT.lastError = err or 'Could not mount the transferred chart package'
      BBT.send('chart.status', { verified = false, reason = BBT.lastError })
    end
  elseif message.type == 'chart.transfer_failed' then
    BBT.chartTransfer = {state='failed'}
    BBT.lastError = message.payload.message or 'Chart transfer failed'
  elseif message.type == 'control.progress' then
    if BBT.pendingRequestId and message.payload.requestId == BBT.pendingRequestId then
      BBT.pendingRequestProgress = message.payload.stage or message.payload.message
    end
  elseif message.type == 'control.ack' then
    if BBT.pendingRequestId and message.payload.requestId == BBT.pendingRequestId then
      BBT.lastCompletedRequestId = BBT.pendingRequestId
      clearPendingRequest()
    end
  elseif message.type == 'runtime.error' or message.type == 'control.error' then
    BBT.lastError = message.payload.message or 'The runtime rejected the command'
    if message.type == 'runtime.error' then BBT.runtimeStarting = false end
    if message.payload.requestId and message.payload.requestId == BBT.pendingRequestId then
      clearPendingRequest()
    end
  elseif message.type == 'runtime.disconnected' then
    BBT.companionConnected = false
    BBT.connected = false
    BBT.runtimeStarting = true
    BBT.connectionStatus = 'reconnecting'
    BBT.chartTransfer = nil
    BBT.runtimeLaunchStatus = message.payload.phase or 'runtime disconnected; reconnecting'
    if BBT.pendingRequestId then
      BBT.lastError = message.payload.message or 'The runtime disconnected before the Online action completed. Reconnecting; please retry.'
      clearPendingRequest()
    end
  elseif message.type == 'runtime.launch_status' then
    BBT.runtimeLaunchStatus = message.payload.phase
  elseif message.type == 'clock.pong' then
    local clientSend = message.payload.clientSendTimeMs
    local companionReceive = message.payload.companionReceiveTimeMs
    local serverSend = message.payload.serverSendTimeMs
    if clientSend and companionReceive and serverSend then
      local roundTrip = math.max(0, companionReceive - clientSend)
      local estimatedServerAtReceipt = serverSend + roundTrip / 2
      BBT.serverMonotonicOffsetMs = estimatedServerAtReceipt - monotonicMs()
      BBT.clockRoundTripMs = roundTrip
      BBT.clockSynchronized = true
    end
  end
end

function BBT.drawCountdown()
  if not BBT.scheduledStartTimeMs then return end
  local remaining = BBT.scheduledStartTimeMs - estimatedServerTimeMs()
  local label = remaining > 0 and tostring(math.max(1, math.ceil(remaining / 1000))) or 'GO'
  love.graphics.setFont(fonts.main)
  color()
  love.graphics.rectangle('fill', project.res.cx - 72, project.res.cy - 42, 144, 84)
  color(1)
  love.graphics.rectangle('line', project.res.cx - 72, project.res.cy - 42, 144, 84)
  love.graphics.printf(label, 0, project.res.cy - 20, project.res.x, 'center')
end

local function truncateRaceName(value, maxChars)
  local text = tostring(value or '')
  if #text <= maxChars then return text end
  -- Stay UTF-8 safe when trimming multi-byte display names.
  local ok, utf8 = pcall(require, 'utf8')
  if ok and utf8 and utf8.len and utf8.offset then
    local lenOk, count = pcall(utf8.len, text)
    if lenOk and count then
      if count <= maxChars then return text end
      local cutOk, bytePos = pcall(utf8.offset, text, math.max(1, maxChars))
      if cutOk and bytePos then return text:sub(1, bytePos - 1) .. '.' end
    end
  end
  return text:sub(1, math.max(1, maxChars - 1)) .. '.'
end

local function formatOrdinal(value)
  local n = math.floor(tonumber(value) or 1)
  local mod100 = n % 100
  if mod100 >= 11 and mod100 <= 13 then return tostring(n) .. 'th' end
  local mod10 = n % 10
  if mod10 == 1 then return tostring(n) .. 'st' end
  if mod10 == 2 then return tostring(n) .. 'nd' end
  if mod10 == 3 then return tostring(n) .. 'rd' end
  return tostring(n) .. 'th'
end

local function buildRaceHudState()
  if not BBT.hudEnabled or BBT.context.lobbyId == 'offline' or not BBT.lastLobby then return nil end
  if BBTRenderer and BBTRenderer.active then return nil end
  if cs and cs.vfx and cs.vfx.drawUI == false and BBT.connected then return nil end

  local player = BBT.currentPlayer()
  local racers = {}
  for _, value in ipairs(BBT.lastLobby.participants or {}) do
    if value.role ~= 'spectator' and value.admitted ~= false then
      racers[#racers + 1] = value
    end
  end
  table.sort(racers, function(a, b)
    local ra = tonumber(a.rank) or math.huge
    local rb = tonumber(b.rank) or math.huge
    if ra ~= rb then return ra < rb end
    return (tonumber(a.accuracy) or 0) > (tonumber(b.accuracy) or 0)
  end)

  local total = math.max(1, #racers)
  local rank = player and tonumber(player.rank) or tonumber(BBT.lastRank) or 1
  if rank < 1 then rank = 1 end
  if rank > total then rank = total end

  local showIndicator = not (BBT.modConfig and BBT.modConfig.showConnectionIndicator == false)
  local header = formatOrdinal(rank) .. ' / ' .. tostring(total)
  local sublabel = 'place'
  if showIndicator then
    sublabel = BBT.connected and 'place - online' or 'place - reconnecting'
  end

  local details = { sublabel }
  local playerAcc = player and tonumber(player.accuracy) or nil
  local gfx = savedata and savedata.options and savedata.options.graphics or nil
  if total > 1 and player and playerAcc ~= nil then
    local leader = racers[1]
    local rival = nil
    local rivalLabel = nil
    local compareTarget = nil
    if rank == 1 then
      for _, candidate in ipairs(racers) do
        if candidate ~= player then
          compareTarget = candidate
          rival = candidate
          rivalLabel = '#2'
          break
        end
      end
    else
      if leader and leader ~= player then
        compareTarget = leader
        rivalLabel = '#1'
      end
      -- Show the racer directly ahead when in 3rd or lower so the player sees
      -- both their gap to 1st and the immediate position to overtake.
      local ahead = racers[rank - 1]
      rival = (ahead and ahead ~= player) and ahead or compareTarget
    end
    if compareTarget then
      local targetAcc = tonumber(compareTarget.accuracy) or 100
      local delta = playerAcc - targetAcc
      if math.abs(delta) < 0.005 then
        details[#details + 1] = 'tied with ' .. rivalLabel
      elseif rank == 1 then
        details[#details + 1] = string.format('%+.2f%% ahead of %s', delta, rivalLabel)
      else
        details[#details + 1] = string.format('%+.2f%% behind %s', delta, rivalLabel)
      end
    end
    if rival then
      local rivalRank = tonumber(rival.rank) or (rank == 1 and 2 or 1)
      local rivalAcc = tonumber(rival.accuracy) or 100
      details[#details + 1] = string.format(
        '#%d %s %.2f%%',
        rivalRank,
        truncateRaceName(rival.displayName or 'Rival', 9),
        rivalAcc
      )
    end
  elseif player and playerAcc ~= nil then
    if not gfx or gfx.showAccuracy ~= false then
      details[#details + 1] = string.format('%.2f%%', playerAcc)
    end
  end

  local progressMode = gfx and gfx.showProgressToNextRank or 'off'
  local showStandingBar = total > 1 and progressMode ~= 'off'
  local fillRatio = total > 1 and math.max(0, math.min(1, (total - rank) / (total - 1))) or 1

  return {
    header = header,
    detailsText = table.concat(details, '\n'),
    detailCount = #details,
    rank = rank,
    total = total,
    showStandingBar = showStandingBar,
    fillRatio = fillRatio,
  }
end

BBT.raceHudState = buildRaceHudState

function BBT.drawRaceHud()
  local hud = buildRaceHudState()
  if not hud then return end
  -- Beatblock 1.9.2a revamped its HUD into modular Top-Middle (combo), Top-Right
  -- (accuracy, judgement counts, live rank badge, rank progress ring/bar), and
  -- bottom-corner tracks, all drawn with outline() and cs.vfx.uiColor. Anchor
  -- the online race HUD to the unoccupied Top-Left corner using the exact same
  -- native typography and outline contract so both HUDs coexist cleanly.
  local x = hud.showStandingBar and 15 or 5
  local uiColor = (cs and cs.vfx and cs.vfx.uiColor) or 1
  local myOutline = cs and cs.outline or nil
  if cs and type(cs.outlineOnlyHUD) == 'number' and cs.outlineOnlyHUD > -1 then
    myOutline = cs.outlineOnlyHUD
  end
  local previousFont = love.graphics.getFont and love.graphics.getFont() or nil
  local previousLineWidth = love.graphics.getLineWidth and love.graphics.getLineWidth() or nil

  local function drawContent()
    color(uiColor)
    if fonts and fonts.digitalDisco then love.graphics.setFont(fonts.digitalDisco) end
    love.graphics.printf(hud.header, x, 5, 175, 'left')
    if fonts and fonts.main then love.graphics.setFont(fonts.main) end
    love.graphics.printf(hud.detailsText, x, 17, 175, 'left')
    if hud.showStandingBar and love.graphics.line and love.graphics.setLineWidth then
      local barX = 7
      local barY = 8
      local barHeight = math.max(26, 12 + hud.detailCount * 8)
      love.graphics.setLineWidth(1)
      love.graphics.line(barX - 2, barY, barX + 3, barY)
      love.graphics.line(barX - 2, barY + barHeight, barX + 3, barY + barHeight)
      love.graphics.line(barX + 0.5, barY, barX + 0.5, barY + barHeight)
      love.graphics.setLineWidth(3)
      love.graphics.line(
        barX + 0.5,
        barY + barHeight,
        barX + 0.5,
        barY + barHeight - (barHeight * hud.fillRatio)
      )
    end
  end

  if type(outline) == 'function' then
    outline(drawContent, myOutline)
  else
    drawContent()
  end

  if previousLineWidth and love.graphics.setLineWidth then
    love.graphics.setLineWidth(previousLineWidth)
  end
  if previousFont and love.graphics.setFont then
    love.graphics.setFont(previousFont)
  end
end

local function firstScoringBeat()
  if not (cs and type(cs.playEvents) == 'table' and Event and Event.hitCount) then return nil end
  local first = nil
  for _, event in ipairs(cs.playEvents) do
    local beat = nil
    if event.type == 'mine' then
      beat = tonumber(event.time)
    elseif event.type == 'mineHold' then
      beat = (tonumber(event.time) or 0) + (tonumber(event.duration) or 0)
    elseif Event.hitCount[event.type] then
      local ok, count = pcall(Event.hitCount[event.type], event)
      if ok and type(count) == 'number' and count > 0 then beat = tonumber(event.time) end
    end
    if beat and (not first or beat < first) then first = beat end
  end
  -- Decorative/no-score charts still need a deterministic release point.
  return first or tonumber(cs.startBeat) or tonumber(cs.cBeat)
end

function BBT.update(dt)
  if BBT.disabled then return end
  BBT.installHooks()
  if BBTRenderer and BBTRenderer.active then BBTRenderer.update() end
  if not BBT.sessionActive then return end
  if BBT.ipcThread then
    local workerRunning = BBT.ipcThread:isRunning()
    if not BBT.runtimeLaunchStatus then BBT.runtimeLaunchStatus = workerRunning and 'ipc worker running' or 'ipc worker stopped' end
    if not workerRunning then
      local workerError = BBT.ipcThread:getError()
      BBT.runtimeStarting = false
      BBT.runtimeLaunchStatus = 'ipc worker stopped'
      if workerError then BBT.lastError = 'Runtime IPC stopped: ' .. tostring(workerError) end
    end
  end
  local incoming = love.thread.getChannel('bbt_inbound')
  local processed=0
  -- A stalled or backgrounded game may resume to a full bounded backlog.
  -- Amortize JSON/event work so recovery cannot monopolize a render frame.
  while incoming:getCount()>0 and processed<MAX_INBOUND_PER_FRAME do
    handleCommand(incoming:pop())
    processed=processed+1
  end
  if BBT.pendingRequestId and BBT.pendingRequestDeadlineMs and monotonicMs() >= BBT.pendingRequestDeadlineMs then
    local kind = BBT.pendingRequestKind or 'Online action'
    BBT.lastError = kind .. ' did not receive a runtime response. Check the runtime connection and retry.'
    clearPendingRequest()
  end
  BBT.snapshotTimer = BBT.snapshotTimer + dt
  BBT.renderTimer = BBT.renderTimer + dt
  BBT.keyframeTimer = BBT.keyframeTimer + dt
  BBT.heartbeatTimer = (BBT.heartbeatTimer or 0) + dt
  local inGame = cs and cs.name ~= 'Results' and cs.level and not cs.results
  if inGame and (not BBT.renderAnchorState or BBT.renderAnchorState.game ~= cs) then
    BBT.renderAnchorState = {game=cs, firstNoteBeat=nil, sent=false}
  elseif not inGame then
    BBT.renderAnchorState = nil
  end
  if inGame and BBT.renderAnchorState and not BBT.renderAnchorState.firstNoteBeat then
    BBT.renderAnchorState.firstNoteBeat = firstScoringBeat()
  end
  if BBT.heartbeatTimer >= 2 then
    BBT.heartbeatTimer = BBT.heartbeatTimer - 2
    BBT.send('client.ping',{instanceId=CLIENT_INSTANCE_ID})
  end
  if BBT.companionConnected and BBT.runtimeLastSeenMs and monotonicMs()-BBT.runtimeLastSeenMs>6000 then
    BBT.companionConnected=false; BBT.connected=false; BBT.connectionStatus='reconnecting'; BBT.runtimeStarting=true
    BBT.runtimeLaunchStatus='runtime heartbeat lost; reconnecting'
    if BBT.pendingRequestId then BBT.lastError='The runtime stopped responding. Reconnecting; please retry.'; clearPendingRequest() end
  end
  -- A renderer needs exact 60 Hz input while playing, but idle Online screens
  -- only need an occasional held-state sample. Avoid serializing and parsing
  -- ninety JSON envelopes per second when no chart is active.
  local renderInterval = inGame and 1 / 60 or 1 / 5
  if BBT.renderTimer >= renderInterval then
    BBT.renderTimer = math.min(BBT.renderTimer - renderInterval, renderInterval)
    local tapMask = 0
    if maininput and maininput.down then
      local ok1, down1 = pcall(maininput.down, maininput, 'tap1')
      local ok2, down2 = pcall(maininput.down, maininput, 'tap2')
      if ok1 and down1 then tapMask = tapMask + 1 end
      if ok2 and down2 then tapMask = tapMask + 2 end
    end
    local flags = 0
    -- Loading a chart creates cs.level while Beatblock is still start-pending
    -- and paused. Publishing that as "playing" lets a delayed renderer start
    -- before the participant's real synchronized first frame.
    local renderPlaying = inGame and not cs.startPending and not cs.paused
    local anchor = BBT.renderAnchorState
    if renderPlaying and anchor and anchor.firstNoteBeat
      and cs.cBeat >= anchor.firstNoteBeat and not anchor.sent then
      local offset = savedata and savedata.options and savedata.options.game
        and tonumber(savedata.options.game.inputOffset) or 0
      anchor.sent = BBT.send('render.anchor', {
        firstNoteBeat=anchor.firstNoteBeat, inputOffsetMs=offset,
      }) == true
    end
    if renderPlaying then flags = flags + 1 end
    if cs and cs.paused then flags = flags + 2 end
    -- These bits are a same-frame fallback for the ordered input.tap event.
    -- Reading input state is non-consuming, so native judgement still receives
    -- the identical edge later in GameManager:updateTaps.
    if maininput and maininput.pressed then
      local ok1, pressed1 = pcall(maininput.pressed, maininput, 'tap1')
      local ok2, pressed2 = pcall(maininput.pressed, maininput, 'tap2')
      local ok3, mouse1 = pcall(maininput.pressed, maininput, 'mouse1')
      local ok4, mouse2 = pcall(maininput.pressed, maininput, 'mouse2')
      local click = savedata and savedata.options and savedata.options.game
        and savedata.options.game.disableClick == false
      if (ok1 and pressed1) or (ok2 and pressed2)
        or (click and ((ok3 and mouse1) or (ok4 and mouse2))) then flags = flags + 4 end
    end
    if maininput and maininput.released then
      local ok1, released1 = pcall(maininput.released, maininput, 'tap1')
      local ok2, released2 = pcall(maininput.released, maininput, 'tap2')
      local ok3, mouse1 = pcall(maininput.released, maininput, 'mouse1')
      -- Match Beatblock's native getTapInputs contract, including its mouse2
      -- press-as-release behavior, so fallback and authoritative judgement agree.
      local ok4, mouse2 = pcall(maininput.pressed, maininput, 'mouse2')
      local click = savedata and savedata.options and savedata.options.game
        and savedata.options.game.disableClick == false
      if (ok1 and released1) or (ok2 and released2)
        or (click and ((ok3 and mouse1) or (ok4 and mouse2))) then flags = flags + 8 end
    end
    BBT.send('render.sample', { beat = cs and cs.cBeat or 0, paddleAngle = cs and cs.p and cs.p.angle or 0, tapMask = tapMask, flags = flags })
  end
  if BBT.keyframeTimer >= 1 then
    BBT.keyframeTimer = math.min(BBT.keyframeTimer - 1, 1)
    -- Results does not retain every live Game counter. Preserve the final
    -- results=true keyframe emitted by goToResults instead of replacing it
    -- with an incomplete idle-state snapshot one second later.
    if inGame then emitRenderKeyframe(nil, false) end
  end
  -- Score mutations remain event-driven. Fifteen gameplay snapshots per second
  -- are enough for overlays; idle screens publish only a two-Hz liveness state.
  local snapshotInterval = inGame and 1 / 15 or 1 / 2
  if BBT.snapshotTimer < snapshotInterval then return end
  BBT.snapshotTimer = math.min(BBT.snapshotTimer - snapshotInterval, snapshotInterval)
  local current = totals()
  local runReady = inGame and current.maxHits > 0
  if runReady and not BBT.wasRunReady then
    BBT.launching = false
    BBT.resultsReportedRunId = nil
    BBT.context.runId = 'run_' .. tostring(os.time()) .. '_' .. tostring(math.random(100000, 999999))
    BBT.runSequence = 0
    BBT.send('run.started', {
      lobbyId = BBT.context.lobbyId,
      runId = BBT.context.runId,
      maxHits = current.maxHits,
      chartHash = BBT.localChart and BBT.localChart.hash or nil,
      variant = BBT.localChart and BBT.localChart.variantName or nil,
    })
  end
  if runReady then flushScoreDelta(false) end
  BBT.wasRunReady = runReady
  BBT.wasInGame = inGame
  local songName = inGame and cs.level.metadata and cs.level.metadata.songName or 'No chart'
  local health = cs and cs.currentHealth or -1
  BBT.send('gameplay.snapshot', {
    state = inGame and (cs.paused and 'paused' or 'playing') or 'idle',
    playerName = BBT.context.playerName,
    songName = songName,
    lobbyName = BBT.context.lobbyName,
    accuracy = accuracy(current),
    combo = current.combo,
    misses = current.misses,
    rank = BBT.lastRank or 1,
    progress = current.maxHits > 0 and math.min(1, current.currentMaxHits / current.maxHits) or 0,
    connected = BBT.connected,
    health = health,
    updatedAtMs = estimatedServerTimeMs(),
  })
end

return BBT
