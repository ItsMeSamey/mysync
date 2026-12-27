"""Regenerate Android launcher assets from the desktop SVG."""
import xml.etree.ElementTree as ET
from pathlib import Path

here = Path(__file__).resolve().parent
bg, mark = ET.parse(here / "centeral.svg").getroot()
ns = 'xmlns:android="http://schemas.android.com/apk/res/android"'
for app in ("app", "account/app"):
    res = here.parent / "android" / app / "src/main/res"
    (res / 'values').mkdir(exist_ok=True)
    (res / ('values/centeral_icon.xml' if app == 'app' else 'values/colors.xml')).write_text(
        f'<resources><color name="icon_background">{bg.get("fill")}</color></resources>\n')
    for name, layers in [('ic_launcher', [bg, mark]), ('centeral_mark', [mark])]:
        if app != 'app' and name == 'ic_launcher': continue
        content = ''.join(f'    <path android:fillColor="{layer.get("fill")}" android:pathData="{layer.get("d")}" />\n' for layer in layers)
        (res / f'drawable/{name}.xml').write_text(
            f'<vector {ns} android:width="108dp" android:height="108dp" android:viewportWidth="108" android:viewportHeight="108">\n{content}</vector>\n')
    for api in (26, 33):
        mono = '    <monochrome android:drawable="@drawable/centeral_mark" />\n' if api >= 33 else ''
        (res / f'mipmap-anydpi-v{api}').mkdir(exist_ok=True)
        (res / f'mipmap-anydpi-v{api}/ic_launcher.xml').write_text(
            f'<adaptive-icon {ns}>\n    <background android:drawable="@color/icon_background" />\n    <foreground android:drawable="@drawable/centeral_mark" />\n{mono}</adaptive-icon>\n')
