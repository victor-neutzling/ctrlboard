// Set this to the connector name shown in KDE Display Configuration if
// workspace.screens[0] is not the primary display. Leave empty to use [0].
var PRIMARY_OUTPUT_NAME = "";
var CTRLBOARD_PANEL_TITLE = "Ctrlboard";

function getPrimaryOutput() {
    if (PRIMARY_OUTPUT_NAME) {
        for (var i = 0; i < workspace.screens.length; i++) {
            if (workspace.screens[i].name === PRIMARY_OUTPUT_NAME) {
                return workspace.screens[i];
            }
        }
    }
    return workspace.screens.length > 0 ? workspace.screens[0] : null;
}

function moveNewWindowToPrimary(window) {
    if (!window || !window.normalWindow) {
        return;
    }

    // Keep Ctrlboard's touch panel on its configured touchscreen display.
    if (window.caption === CTRLBOARD_PANEL_TITLE) {
        return;
    }

    var primary = getPrimaryOutput();
    if (primary && window.output !== primary) {
        workspace.sendClientToScreen(window, primary);
    }
}

// Existing windows stay where they are. Dialogs and utility windows are
// excluded by normalWindow, so the in-panel app selector remains untouched.
workspace.windowAdded.connect(moveNewWindowToPrimary);
