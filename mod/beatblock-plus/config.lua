mod.config.showConnectionIndicator = helpers.InputBool('Show connection indicator', mod.config.showConnectionIndicator)
imgui.SetItemTooltip('Show the Beatblock Online connection status in the in-game race HUD.')
if BBT then BBT.modConfig = mod.config end
