//! The pages of the Windows settings.

/// Name, address without `ms-settings:`, and other words that people use for it, in English and Russian.
pub const PAGES: &[(&str, &str, &str)] = &[
    ("Settings", "", "windows options preferences параметры настройки"),
    ("Display", "display", "screen monitor resolution scale brightness hdr orientation экран монитор дисплей разрешение масштаб яркость"),
    ("Night light", "nightlight", "blue light warm colors ночной свет"),
    ("Sound", "sound", "audio volume speaker microphone headphones output input звук громкость динамики микрофон наушники"),
    ("Volume mixer", "apps-volume", "sound audio per app микшер громкости"),
    ("Notifications", "notifications", "alerts banners уведомления"),
    ("Focus", "quiethours", "do not disturb quiet hours фокусировка не беспокоить"),
    ("Power and battery", "powersleep", "sleep energy saver screen off plan питание батарея сон спящий режим"),
    ("Storage", "storagesense", "disk space cleanup temporary files память хранилище место на диске очистка временные файлы"),
    ("Multitasking", "multitasking", "snap windows virtual desktops многозадачность окна рабочие столы"),
    ("Clipboard", "clipboard", "history copy paste sync буфер обмена"),
    ("Remote Desktop", "remotedesktop", "rdp удаленный рабочий стол"),
    (
        "About this PC",
        "about",
        "system information version rename computer specifications о системе сведения характеристики имя компьютера",
    ),
    ("Optional features", "optionalfeatures", "add windows component дополнительные компоненты"),
    ("Bluetooth and devices", "bluetooth", "pair headphones mouse connect блютуз устройства"),
    ("Printers and scanners", "printers", "add printer принтеры сканеры"),
    ("Mouse", "mousetouchpad", "pointer speed scroll wheel buttons мышь указатель скорость"),
    ("Touchpad", "devices-touchpad", "gestures tap сенсорная панель тачпад"),
    ("Typing", "typing", "autocorrect spelling keyboard suggestions ввод автозамена правописание клавиатура"),
    ("Pen and Windows Ink", "pen", "stylus перо"),
    ("AutoPlay", "autoplay", "usb drive memory card автозапуск флешка"),
    ("USB", "usb", "connection problems charging флешка подключение"),
    ("Network and internet", "network", "connection status ip сеть интернет"),
    ("Wi-Fi", "network-wifi", "wlan wireless internet вайфай беспроводная сеть"),
    ("Ethernet", "network-ethernet", "lan cable dns ip address кабель локальная сеть"),
    ("VPN", "network-vpn", "private network впн"),
    ("Mobile hotspot", "network-mobilehotspot", "share internet tethering точка доступа раздать интернет"),
    ("Airplane mode", "network-airplanemode", "flight wireless off режим в самолете"),
    ("Proxy", "network-proxy", "server прокси"),
    ("Data usage", "datausage", "traffic metered использование данных трафик"),
    ("Personalization", "personalization", "theme look персонализация оформление"),
    ("Background", "personalization-background", "wallpaper desktop picture фон обои рабочего стола"),
    ("Colors", "colors", "dark mode light mode accent transparency цвета темная тема светлая тема"),
    ("Themes", "themes", "desktop icons sounds темы"),
    ("Lock screen", "lockscreen", "sign in picture экран блокировки"),
    ("Start", "personalization-start", "start menu pinned recent меню пуск"),
    ("Taskbar", "taskbar", "icons alignment tray widgets панель задач"),
    ("Fonts", "fonts", "typeface install шрифты"),
    ("Installed apps", "appsfeatures", "uninstall remove program change приложения удалить программу"),
    ("Default apps", "defaultapps", "browser file type open with приложения по умолчанию браузер"),
    ("Startup apps", "startupapps", "autostart boot sign in автозагрузка"),
    ("Accounts", "yourinfo", "user picture name profile учетная запись аккаунт пользователь"),
    ("Email and accounts", "emailandaccounts", "mail почта"),
    ("Sign-in options", "signinoptions", "password pin windows hello fingerprint face варианты входа пароль пин-код отпечаток"),
    ("Family and other users", "otherusers", "add account child семья другие пользователи"),
    ("Date and time", "dateandtime", "clock time zone дата время часы часовой пояс"),
    ("Language and region", "regionlanguage", "keyboard layout country format язык регион раскладка клавиатуры"),
    ("Speech", "speech", "voice recognition речь голос"),
    ("Game Bar", "gaming-gamebar", "xbox overlay controller игровая панель"),
    ("Captures", "gaming-gamedvr", "record screen clips запись экрана"),
    ("Game Mode", "gaming-gamemode", "performance игровой режим"),
    ("Accessibility", "easeofaccess", "ease of access специальные возможности"),
    ("Text size", "easeofaccess-display", "bigger letters font размер текста"),
    ("Magnifier", "easeofaccess-magnifier", "zoom экранная лупа"),
    ("Contrast themes", "easeofaccess-highcontrast", "high contrast контрастные темы"),
    ("Mouse pointer and touch", "easeofaccess-mousepointer", "cursor size color указатель мыши курсор"),
    ("Narrator", "easeofaccess-narrator", "screen reader экранный диктор"),
    ("Captions", "easeofaccess-closedcaptioning", "subtitles субтитры"),
    ("Accessibility keyboard", "easeofaccess-keyboard", "sticky keys on-screen keyboard print screen залипание клавиш экранная клавиатура"),
    ("Privacy and security", "privacy", "permissions конфиденциальность разрешения"),
    (
        "Windows Security",
        "windowsdefender",
        "antivirus virus threat protection firewall defender безопасность windows антивирус защитник брандмауэр",
    ),
    ("Location", "privacy-location", "gps where am i расположение местоположение"),
    ("Camera privacy", "privacy-webcam", "webcam access permission камера"),
    ("Microphone privacy", "privacy-microphone", "access permission микрофон"),
    ("Diagnostics and feedback", "privacy-feedback", "telemetry data диагностика отзывы телеметрия"),
    ("Activation", "activation", "product key license активация ключ"),
    ("Troubleshoot", "troubleshoot", "problem fix repair устранение неполадок"),
    ("Recovery", "recovery", "reset this pc advanced startup go back восстановление сброс"),
    ("For developers", "developers", "developer mode для разработчиков"),
    ("Windows Update", "windowsupdate", "check for updates patch обновление"),
    ("Update history", "windowsupdate-history", "uninstall updates журнал обновлений"),
];

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    #[test]
    fn every_page_is_there_once() {
        let names: HashSet<_> = super::PAGES.iter().map(|page| page.0).collect();
        let addresses: HashSet<_> = super::PAGES.iter().map(|page| page.1).collect();
        assert_eq!((names.len(), addresses.len()), (super::PAGES.len(), super::PAGES.len()));
        let is_plain = |address: &str| address.bytes().all(|byte| byte.is_ascii_lowercase() || byte == b'-');
        assert!(super::PAGES.iter().all(|(name, address, _)| !name.is_empty() && is_plain(address)));
    }
}
