import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

void main() => runApp(const MaterialApp(home: Probe()));

class Probe extends StatefulWidget {
  const Probe({super.key});
  @override
  State<Probe> createState() => _ProbeState();
}

class _ProbeState extends State<Probe> {
  int count = 0;
  int doubles = 0;
  int? downAt;
  int downGap = 0;
  bool expanded = false;
  String menu = 'none';
  String received = 'none';
  String receivedSides = 'none';
  int hovers = 0;
  int drags = 0;
  int drops = 0;
  @override
  void initState() {
    super.initState();
    HardwareKeyboard.instance.addHandler(key);
  }

  @override
  void dispose() {
    HardwareKeyboard.instance.removeHandler(key);
    super.dispose();
  }

  bool key(KeyEvent event) {
    final keyboard = HardwareKeyboard.instance;
    final state =
        '${event.logicalKey.keyLabel} shift=${keyboard.isShiftPressed} ctrl=${keyboard.isControlPressed} cmd=${keyboard.isMetaPressed}';
    print(
      'KEY ${event.runtimeType} $state physical=${event.physicalKey.usbHidUsage} synthesized=${event.synthesized} ${modifierSides()}',
    );
    if (event is KeyDownEvent)
      setState(() {
        received = state;
        receivedSides = modifierSides();
      });
    return false;
  }

  String modifierSides() {
    final keyboard = HardwareKeyboard.instance;
    const keys = [
      (
        'S',
        LogicalKeyboardKey.shiftLeft,
        LogicalKeyboardKey.shiftRight,
        PhysicalKeyboardKey.shiftLeft,
        PhysicalKeyboardKey.shiftRight,
      ),
      (
        'C',
        LogicalKeyboardKey.controlLeft,
        LogicalKeyboardKey.controlRight,
        PhysicalKeyboardKey.controlLeft,
        PhysicalKeyboardKey.controlRight,
      ),
      (
        'M',
        LogicalKeyboardKey.metaLeft,
        LogicalKeyboardKey.metaRight,
        PhysicalKeyboardKey.metaLeft,
        PhysicalKeyboardKey.metaRight,
      ),
      (
        'O',
        LogicalKeyboardKey.altLeft,
        LogicalKeyboardKey.altRight,
        PhysicalKeyboardKey.altLeft,
        PhysicalKeyboardKey.altRight,
      ),
    ];
    final logical = keys
        .map(
          (k) =>
              '${k.$1}${keyboard.logicalKeysPressed.contains(k.$2) ? 1 : 0}${keyboard.logicalKeysPressed.contains(k.$3) ? 1 : 0}',
        )
        .join('/');
    final physical = keys
        .map(
          (k) =>
              '${k.$1}${keyboard.physicalKeysPressed.contains(k.$4) ? 1 : 0}${keyboard.physicalKeysPressed.contains(k.$5) ? 1 : 0}',
        )
        .join('/');
    return 'logical=$logical physical=$physical';
  }

  void tracePointer(PointerEvent event) => print(
    'FRAMEWORK POINTER ${event.runtimeType} x=${event.position.dx} y=${event.position.dy} wall=${DateTime.now().microsecondsSinceEpoch} ${modifierSides()}',
  );

  void pointer(PointerEvent e) {
    final now = DateTime.now().microsecondsSinceEpoch;
    if (e is PointerDownEvent) {
      if (downAt != null) downGap = now - downAt!;
      downAt = now;
    }
    print(
      "POINTER ${e.runtimeType} us=${e.timeStamp.inMicroseconds} x=${e.position.dx} y=${e.position.dy} buttons=${e.buttons} wall=$now",
    );
  }

  @override
  Widget build(BuildContext context) => Scaffold(
    body: Focus(
      autofocus: true,
      child: Listener(
        onPointerDown: tracePointer,
        onPointerUp: tracePointer,
        onPointerMove: tracePointer,
        onPointerHover: (event) => print(
          'FRAMEWORK HOVER x=${event.position.dx} y=${event.position.dy}',
        ),
        child: Center(
          child: SizedBox(
            width: 320,
            child: Column(
              mainAxisSize: MainAxisSize.min,
              children: [
                Text('Received: $received'),
                Text('Sides: $receivedSides'),
                PopupMenuButton<String>(
                  tooltip: 'Open probe menu',
                  onSelected: (value) => setState(() => menu = value),
                  itemBuilder: (_) => const [
                    PopupMenuItem(
                      value: 'chosen',
                      child: Text('Choose probe item'),
                    ),
                  ],
                  child: const Text('Open probe menu'),
                ),
                Text('Menu: $menu'),
                TextButton(
                  onPressed: () => showDialog<void>(
                    context: context,
                    barrierLabel: '',
                    barrierDismissible: false,
                    builder: (dialogContext) => AlertDialog(
                      content: const Text('Blocking probe dialog'),
                      actions: [
                        TextButton(
                          onPressed: () => Navigator.pop(dialogContext),
                          child: const Text('Close probe dialog'),
                        ),
                      ],
                    ),
                  ),
                  child: const Text('Open probe dialog'),
                ),
                Semantics(
                  expanded: expanded,
                  label: 'Probe folder',
                  child: GestureDetector(
                    onTap: () {
                      setState(() => expanded = !expanded);
                      print(
                        'SEMANTICS hasExpandedState=true isExpanded=$expanded',
                      );
                    },
                    child: Text(expanded ? 'Folder open' : 'Folder closed'),
                  ),
                ),
                MouseRegion(
                  onHover: (event) {
                    setState(() => hovers++);
                    print(
                      'HOVER x=${event.position.dx} y=${event.position.dy}',
                    );
                  },
                  child: SizedBox(
                    width: 320,
                    height: 60,
                    child: Row(
                      children: [
                        Semantics(
                          container: true,
                          label: 'Drag source',
                          child: Draggable<String>(
                            data: 'probe',
                            feedback: const Material(
                              child: SizedBox(
                                width: 100,
                                height: 40,
                                child: Text('Probe dragging'),
                              ),
                            ),
                            onDragUpdate: (event) {
                              setState(() => drags++);
                              print(
                                'DRAG_UPDATE x=${event.globalPosition.dx} y=${event.globalPosition.dy} wall=${DateTime.now().microsecondsSinceEpoch} ${modifierSides()}',
                              );
                            },
                            onDragEnd: (details) => print(
                              'DRAG_END accepted=${details.wasAccepted} wall=${DateTime.now().microsecondsSinceEpoch} ${modifierSides()}',
                            ),
                            child: Container(
                              width: 140,
                              height: 60,
                              color: Colors.amber,
                              child: const Center(child: Text('Drag probe')),
                            ),
                          ),
                        ),
                        const SizedBox(width: 40),
                        Semantics(
                          container: true,
                          label: 'Drop target',
                          child: DragTarget<String>(
                            onAcceptWithDetails: (details) {
                              setState(() => drops++);
                              print(
                                'DROP count=$drops data=${details.data} wall=${DateTime.now().microsecondsSinceEpoch} ${modifierSides()}',
                              );
                            },
                            builder: (context, candidate, rejected) =>
                                Container(
                                  width: 140,
                                  height: 60,
                                  color: candidate.isEmpty
                                      ? Colors.green
                                      : Colors.lightGreenAccent,
                                  child: const Center(
                                    child: Text('Drop probe'),
                                  ),
                                ),
                          ),
                        ),
                      ],
                    ),
                  ),
                ),
                Row(
                  children: [
                    Text('누름 횟수: $count'),
                    const Spacer(),
                    Text('Drops: $drops'),
                  ],
                ),
                Text('더블탭 횟수: $doubles'),
                Text('누름 간격: $downGap'),
                Listener(
                  onPointerDown: pointer,
                  onPointerUp: pointer,
                  child: InkWell(
                    onTap: () {
                      setState(() => count++);
                      print('TAP $count');
                    },
                    onDoubleTap: () {
                      setState(() => doubles++);
                      print('DOUBLE $doubles');
                    },
                    child: Container(
                      width: 320,
                      height: 100,
                      color: Colors.blue,
                      child: const Text('더블클릭 시험'),
                    ),
                  ),
                ),
                ElevatedButton(
                  onPressed: () {
                    setState(() => count++);
                    print('누름 횟수: $count');
                  },
                  child: const Text('횟수 늘리기'),
                ),
                const TextField(
                  decoration: InputDecoration(labelText: '검증 입력'),
                ),
              ],
            ),
          ),
        ),
      ),
    ),
  );
}
