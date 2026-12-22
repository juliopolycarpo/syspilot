# UI glossary

One word per concept, everywhere: in the app, the command line's output, the
README and release notes. A new piece of text uses these words or adds a row
here first.

Text is in sentence case, in US English, with contractions ("can't", not
"cannot"). Sentences say what the user will notice, not what the registry
does; the exact values are detail for the Advanced level.

## Things

| Term | Means | Not |
| ---- | ----- | --- |
| Tweak | A setting from the built-in catalog that SysPilot can keep in place. | Hack, optimization, fix |
| Check | A catalog entry that only reports (for example, whether Secure Boot is on). It has no switch. | Audit, test |
| Custom action | A registry value, service start type, power setting or command the user defined, kept in place like a tweak. | Rule, script |
| Level | How much the app shows: **Simple** or **Advanced**. Switched with the *Show advanced settings* check box, in the title bar and in Settings. | Mode, profile |
| Profile | The file that lists what is turned on, with the custom actions and the fan curves. Used on the command line and in the documentation, and on the Fans page, which says where curves are set. Nowhere else in the app. | Config |
| History | The record of what SysPilot applied, restored and turned off. | Log |
| Sensor | One reading of the hardware. | Probe, metric |
| Sensor log | The CSV files of recorded readings. | History |
| Hidden reading | A sensor the user took off the Sensors page, for example a motherboard input nothing is connected to. Listed under **Hidden readings** with **Show**; it is still read and logged. Per user, kept with the level and theme. | Disabled, removed, muted |
| Hardware access | What reading sensors through the PawnIO driver adds. | Driver features, low-level access |
| Service | The background part that applies settings. | Daemon, agent, engine |
| Fan channel | One fan output of the motherboard, as the board catalog names it (for example "CPU fan"), with the fan input that reports its speed. Its key is the key of its duty sensor, `board.pwm2`. | Fan header, port, PWM |
| Speed | How fast a fan turns, in RPM, from its fan input. | Fan RPM, tach |
| Duty | How much of its full power a fan is driven with, in percent. A fan at 40 % duty doesn't turn at 40 % of its top speed. | PWM, pulse width, level |
| Target | The duty SysPilot last asked for. Shown as a dash while the BIOS controls the fan. | Setpoint, demand |
| Curve | The line from temperature to duty that a fan follows: the hotter, the higher the duty. Set in the profile file, not in the app. | Fan profile, fan table, ramp |
| BIOS | The motherboard's built-in software and its setup screen, also on a PC that has UEFI. The one word for it in every text a user reads, in the app, the command line and the catalog. | Firmware |
| BIOS mode | How the PC starts, UEFI or the older BIOS mode, as Windows' System Information labels it. A row of the System page. | Firmware, boot mode |
| BIOS control | The BIOS decides the duty, as it does when SysPilot hasn't taken the fan over. | Auto mode, default mode |
| Fail-safe | A fan held at full speed because a temperature that drives its curve can't be read. SysPilot prefers a loud fan to a hot PC. Shown as the badge Full speed. | Safe mode, emergency |
| Tuning | Setting a device's power limit, clocks, voltages or fan bounds through its own driver, and keeping them set. Per device, with a switch. | Overclocking, undervolting, tweaking |
| Value | One number of a device that tuning can set, with its unit, its range and the driver's default. | Parameter, control, knob |
| Default | The value the driver uses when left alone. What a device goes back to when tuning is turned off. | Stock, factory, original |
| State (of a device) | One of the steps a graphics processor or its memory moves through as it gets busier, each with a clock and a voltage. Numbered as the driver numbers them. | P-state, level, DPM state |
| Power plan | A named set of power settings, such as Balanced. Windows uses one at a time; SysPilot can choose one for plugged in and one for on battery. Each setting has a value for each. | Power scheme, power profile, power mode |
| Plugged in, on battery | The two power sources a plan has a value for. | AC, DC, mains |
| Hibernation | Saving what is open to the disk and turning the PC off. One switch for the PC, in no plan; the plan's "Hibernate after" says when. | Hibernate mode, deep sleep |
| Fast startup | Windows keeping part of itself on the disk at shutdown, to start faster. Needs hibernation. | Fast boot, hybrid boot |
| Couldn't be read | What the Power page says of hibernation or fast startup when Windows gave the service no answer. The page shows **Unknown** in place of the switch, with a line saying it couldn't be read, and `syspilot-svc status` prints `unknown`. Never shown as off: off is an answer. | Unavailable, error |
| Energy saver | The Windows feature that dims the screen and limits background activity; a plan says from which charge it turns on. Windows' own current name. | Battery saver, power saving mode |
| Memory management | Windows' `MMAgent` settings (application launch prefetching, application prelaunch, memory compression, operation recorder and page combining) shown on the Performance page. | Superfetch, SysMain |
| Read-only board | A board whose fan speeds are shown while SysPilot doesn't control them: its catalog entry isn't validated, it isn't in the catalog, or PawnIO is missing. The page says which. | Locked, unsupported |

## States

Shown as a badge next to a tweak, a check or a history row.

| Badge | Means |
| ----- | ----- |
| Applied | Turned on and in place. |
| Not applied yet | Turned on, but the setting currently has another value. Also a tweak that is on while one it needs is off; its line names that one. |
| Already set | Turned off in SysPilot, but the setting has the tweak's value anyway. Not shown for a tweak with choices, where it wouldn't say which one. |
| Restored | Something changed the setting and SysPilot put it back. |
| Keeps changing | Something keeps changing the setting. SysPilot stopped restoring it and tries again later. Also the badge of a history line that says so, and of the Power settings item when something keeps changing a plan or a setting. The engine, the protocol and the command line call this state *contested*. |
| Blocked by Windows | Windows doesn't allow the change. SysPilot doesn't work around it. |
| Failed | The change was attempted and didn't work; the reason is shown. |
| Turned off | The user turned the tweak off and the previous value was put back. |
| Passed | A check found what it expects. |
| Needs attention | A check found something else. |
| Not available | The tweak doesn't exist on this version of Windows. |
| Can't check | A check can't read the setting, or a turned-on tweak's state can't be read right now (a per-user setting, before that user signs in). |

Shown as a badge next to a fan on the Fans page. A fan that has a problem also
shows a line that says what the service reported; a technical one starts with
**Problem:**.

| Badge | Means |
| ----- | ----- |
| Following curve | SysPilot holds the fan and sets its duty from its curve. |
| Full speed | The fail-safe: a temperature that drives the curve can't be read, so the fan runs at full speed. |
| BIOS control | The BIOS holds the fan. The page says whether that is because the fan has no curve, the curve isn't followed, or SysPilot handed the fan back. |
| Release pending | SysPilot couldn't hand the fan back to the BIOS and tries again. |
| Left alone | The fan was already in manual mode when SysPilot found it, with no saved setting to put back, so SysPilot doesn't touch it. |

Shown as a badge next to a device on the Tuning page. A device left to its
driver has none.

| Badge | Means |
| ----- | ----- |
| Applied | Tuning is on and the device has the saved values. |
| Not applied yet | Tuning is on, but the device has other values right now. SysPilot is setting the saved ones. |
| Keeps changing | Something else keeps changing the values. SysPilot stopped setting them until it is asked again or the PC restarts, wakes or is signed in to. |
| Held back | SysPilot hasn't set the values, and the note says why: Windows didn't shut down normally or a graphics engine stopped responding after they were last set, or cards of one kind changed slots and SysPilot can't tell which card the values belong to. |
| Failed | The values couldn't be set; the reason is shown. |
| Not found | Values are saved for a device that isn't in the PC now. |
| Unsaved | Tuning values were changed in the app and haven't been saved yet. |

Colors carry the same meaning everywhere: green for in place, amber for
something to look at, red for something that didn't happen, gray for
information.

## Actions

| Verb | For | Not |
| ---- | --- | --- |
| Needs | The line under a tweak that is off and does nothing without another tweak that is off too: "Needs" and that tweak's title. Turning it on asks to turn on both. | Requires, depends on, prerequisite |
| Turn on, turn off | A tweak, a custom action, sensor recording, tuning of a device. | Enable, disable, activate, apply |
| Leave alone | The first line of the list of a tweak with choices: SysPilot keeps none of them and puts back what was there. | Off, default, not configured, none |
| Apply again | Trying again with a tweak that isn't in place, tuning values that keep changing, are held back or failed, or power, time and language or memory management settings SysPilot stopped putting back. | Reapply, retry, force |
| Keep these settings | The check box on the Power page: SysPilot applies the plans, their settings, hibernation and fast startup again and puts them back. Unchecked, a change is made once. The Time and language page has one too, for the time zone, the clock settings and your language settings, and the Performance page one for the memory management settings. | Enforce, lock |
| Sync the clock | Setting the clock from a time server on the internet, as Windows' own "Sync now" does. *Sync the clock after applying* does it when Windows starts, the PC wakes up, a setting on the page is changed or put back, and the settings are applied again. | Resync, NTP update |
| Keyboard | A keyboard layout used for a language, as Windows Settings calls it. The default keyboard is the one every app starts with. | Input method, layout, IME, input locale |
| Regional format | How dates, times, numbers and money are written. | Culture, locale |
| Display language | The language of Windows' menus and messages. | UI language, MUI |
| Save | Storing the tuning values entered for a device. They take effect at once if its tuning is on. | Apply, set, commit |
| Discard | Forgetting tuning values that were entered and not saved. | Cancel, reset, revert |
| Use defaults | Entering the driver's default for every tuning value of a device, to be saved or discarded like any other entry. | Reset, restore, factory settings |
| Add | Creating a custom action, or a power plan as a copy of another. | Create, new |
| Remove | Deleting a custom action. Its previous value is put back. Also: deleting the tuning values saved for a device that isn't found, and deleting a power plan, which can't be undone. | Delete |
| Rename | Giving a power plan another name. | Edit |
| Clear | Emptying the history. | Delete, reset |
| Check for updates | Asking whether a new version of SysPilot exists. The noun *check* (above) is a catalog entry that only reports; the verb is this. | Look for, search for |
| Put back | What happens to a setting when its tweak is turned off or after something changed it. | Revert, roll back, undo |
| Restart as administrator | Starting the app again elevated. | Elevate, run as admin |
| Get PawnIO | Opening the driver's official page. SysPilot never installs it. | Install driver |
| Follow curves | The switch on the Fans page that shows whether SysPilot drives fans from their curves. Grayed out: the app can't change it yet. | Enable fan control, auto mode |

The command line keeps its established verbs (`enable`, `disable`, `reapply`):
they are an interface for scripts, and changing them would break their users.

## Translations

The app and the update companion also speak Brazilian Portuguese, Spanish and
French. A translation follows the rules above in its own language: sentence
case, plain words, the user's words rather than the registry's. Each concept
has one word per language, the one Windows uses in that language where
Windows has one. A new piece of text uses these words or adds a row here.

- **Portuguese (Brazil)** addresses the user as *você*.
- **Spanish** is neutral, for Spain and Latin America, and addresses the user
  as *tú*, as Windows does.
- **French** addresses the user as *vous*, puts a no-break space before `:`,
  `?`, `!`, `;` and `%`, and quotes with « » and no-break spaces inside.

| English | Português (Brasil) | Español | Français |
| ------- | ------------------ | ------- | -------- |
| Tweak | Ajuste | Ajuste | Réglage |
| Check (noun) | Verificação | Comprobación | Vérification |
| Custom action | Ação personalizada | Acción personalizada | Action personnalisée |
| Simple, Advanced (level) | Simples, Avançado | Básico, Avanzado | Simple, Avancé |
| Profile | Perfil | Perfil | Profil |
| History | Histórico | Historial | Historique |
| Sensor | Sensor | Sensor | Capteur |
| Reading | Leitura | Lectura | Mesure |
| Sensor log | Log de sensores | Registro de sensores | Journal des capteurs |
| Hardware access | Acesso ao hardware | Acceso al hardware | Accès au matériel |
| Service | Serviço | Servicio | Service |
| Fan | Ventoinha | Ventilador | Ventilateur |
| Speed, duty, target | Velocidade, ciclo, alvo | Velocidad, ciclo, objetivo | Vitesse, cycle, cible |
| Curve | Curva | Curva | Courbe |
| BIOS control | Controle da BIOS | Control de la BIOS | Contrôle par le BIOS |
| Tuning | Ajuste fino | Ajuste fino | Réglage fin |
| Value, default | Valor, padrão | Valor, predeterminado | Valeur, par défaut |
| State (of a device) | Estado | Estado | État |
| Power plan | Plano de energia | Plan de energía | Mode de gestion de l'alimentation |
| Plugged in, on battery | Na tomada, na bateria | Conectado, con batería | Sur secteur, sur batterie |
| Sleep, hibernation | Suspensão, hibernação | Suspensión, hibernación | Veille, veille prolongée |
| Fast startup | Inicialização rápida | Inicio rápido | Démarrage rapide |
| Energy saver | Economia de energia | Ahorro de energía | Économiseur d'énergie |
| Memory management | Gerenciamento de memória | Administración de memoria | Gestion de la mémoire |
| Keyboard, display language | Teclado, idioma de exibição | Teclado, idioma para mostrar | Clavier, langue d'affichage |
| Regional format | Formato regional | Formato regional | Format régional |
| Turn on, turn off | Ativar, desativar | Activar, desactivar | Activer, désactiver |
| Needs | Precisa de | Necesita | Nécessite |
| Leave alone | Não alterar | No modificar | Ne pas modifier |
| Add, remove | Adicionar, remover | Agregar, quitar | Ajouter, supprimer |
| Apply again | Aplicar novamente | Volver a aplicar | Appliquer à nouveau |
| Keep these settings | Manter estas configurações | Mantener esta configuración | Conserver ces paramètres |
| Put back | Restaurar | Restaurar | Rétablir |
| Keeps changing (badge) | Muda sozinho | Sigue cambiando | Change sans cesse |
| Blocked by Windows | Bloqueado pelo Windows | Bloqueado por Windows | Bloqué par Windows |
| Sign in | Entrar | Iniciar sesión | Se connecter |
| Settings (page) | Configurações | Configuración | Paramètres |
