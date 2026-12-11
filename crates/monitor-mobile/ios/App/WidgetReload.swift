import WidgetKit

@_cdecl("mahoquot_reload_widgets")
public func mahoquotReloadWidgets() {
    WidgetCenter.shared.reloadAllTimelines()
}
