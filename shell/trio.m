// Halo: three agent cursors and nothing else.
//
// Codex (white), Claude (orange) and Gemini (Google's colors) sit on the code editor or terminal
// in front. When the editor, or the coding agent working in it (Claude, Codex, Antigravity), shows
// a multiple-choice prompt, each of the three picks an option and its cursor glides onto it as its
// answer streams in. When they differ, a small dark bubble opens from the cursors where they argue
// one round; then the majority's winning cursor clicks the option (through Accessibility AXPress
// in GUI editors, or a digit key in terminals when frontmost and idle: your own mouse never moves).
//
// Safety: prompts that ask for permission (run a command, delete, allow access, trust …) are
// never clicked. The bubble says the prompt needs you and the cursors keep their hands off.
// Clicks only land on elements inside the front editor/terminal window after a fresh re-scan.
//
// Every question, pick and argument goes to <repo>/.halo/handoff.md (written by the Rust core),
// the agents' shared notebook.
#import <Carbon/Carbon.h>
#import <Cocoa/Cocoa.h>
#import <QuartzCore/QuartzCore.h>
#import "cursors.h"
#import "fixcore.h"

static NSString *const kAgents[3] = {@"codex", @"claude", @"gemini"};

static NSString *AgentName(NSString *a) {
  return [a isEqual:@"codex"] ? @"Codex" : [a isEqual:@"claude"] ? @"Claude" : @"Gemini";
}
static NSArray *AgentColors(NSString *a) {
  if ([a isEqual:@"codex"]) return @[ @"#FFFFFF" ];
  if ([a isEqual:@"claude"]) return @[ @"#E8743B" ];
  return @[ @"#4285F4", @"#EA4335", @"#FBBC05", @"#34A853" ];
}

static CGFloat PrimaryH(void) { return NSScreen.screens.firstObject.frame.size.height; }

#pragma mark - Reading the editor & terminal

// One option of a choice prompt.
@interface TOption : NSObject
@property(copy) NSString *text;
@property NSRect frame;        // CG, top-left origin
@property(strong) id element;  // AXUIElementRef, or an NSButton for the test window
@property BOOL isTerminal;     // YES when parsed from a terminal AXTextArea
@property int digit;           // 1-based option number (1..9)
@end
@implementation TOption
@end

static NSString *TText(AXUIElementRef e) {
  NSString *t = ACAXString(e, kAXTitleAttribute);
  if (!t.length) t = ACAXString(e, kAXDescriptionAttribute);
  if (!t.length) {
    NSString *v = ACAXString(e, kAXValueAttribute);
    if (v.length && v.length <= 400) t = v;
  }
  return t ?: @"";
}

static BOOL THasPressAction(AXUIElementRef e) {
  CFArrayRef acts = NULL;
  BOOL ok = NO;
  if (AXUIElementCopyActionNames(e, &acts) == kAXErrorSuccess && acts) {
    ok = [(__bridge NSArray *)acts containsObject:(NSString *)kAXPressAction];
    CFRelease(acts);
  }
  return ok;
}

// The text inside an element whose own title is empty or just a short badge (web cards hold labels in children).
static void TChildText(AXUIElementRef e, int depth, NSMutableArray *out) {
  if (depth > 8 || out.count >= 16) return;
  CFTypeRef kids = NULL;
  if (AXUIElementCopyAttributeValue(e, kAXChildrenAttribute, &kids) == kAXErrorSuccess && kids && CFGetTypeID(kids) == CFArrayGetTypeID()) {
    for (CFIndex i = 0; i < CFArrayGetCount(kids) && i < 40; i++) {
      AXUIElementRef k = (AXUIElementRef)CFArrayGetValueAtIndex(kids, i);
      NSString *r = ACAXString(k, kAXRoleAttribute);
      if ([r isEqual:@"AXStaticText"] || [r isEqual:@"AXHeading"]) {
        NSString *t = [TText(k) stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
        if (t.length && ![out.lastObject isEqual:t]) [out addObject:t];
      } else {
        TChildText(k, depth + 1, out);
      }
    }
  }
  if (kids) CFRelease(kids);
}

static BOOL TIsTerminalTextArea(AXUIElementRef e) {
  AXUIElementRef cur = (AXUIElementRef)CFRetain(e);
  BOOL match = NO;
  for (int hop = 0; hop < 6 && cur; hop++) {
    NSString *d = ACAXString(cur, kAXDescriptionAttribute) ?: @"";
    NSString *t = ACAXString(cur, kAXTitleAttribute) ?: @"";
    NSString *ident = ACAXString(cur, kAXIdentifierAttribute) ?: @"";
    NSString *joined = [NSString stringWithFormat:@"%@ %@ %@", d, t, ident].lowercaseString;
    if ([joined containsString:@"terminal"] || [joined containsString:@"xterm"] || [joined containsString:@"pty"]) {
      match = YES;
      break;
    }
    CFTypeRef parent = NULL;
    if (AXUIElementCopyAttributeValue(cur, kAXParentAttribute, &parent) == kAXErrorSuccess && parent && CFGetTypeID(parent) == AXUIElementGetTypeID()) {
      CFRelease(cur);
      cur = (AXUIElementRef)parent;
    } else {
      if (parent) CFRelease(parent);
      break;
    }
  }
  if (cur) CFRelease(cur);
  return match;
}

static void TWalk(AXUIElementRef e, NSRect win, int depth, BOOL insideLeafBtn, NSMutableArray *buttons, NSMutableArray *texts,
                  NSMutableArray *textAreas, BOOL captureAllTextAreas, AXUIElementRef skipSubtree, int *budget) {
  if (depth > 65 || --(*budget) < 0) return;
  if (skipSubtree && CFEqual(e, skipSubtree)) return;
  NSString *role = ACAXString(e, kAXRoleAttribute) ?: @"";
  // Never monitor or inspect concurrent/inactive tabs in the editor.
  if ([role isEqual:@"AXTabGroup"] || [role isEqual:@"AXTab"]) return;

  static NSSet *pressRoles, *leafBtnRoles;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    pressRoles = [NSSet setWithArray:@[ @"AXButton", @"AXRadioButton", @"AXCheckBox", @"AXMenuItem", @"AXRow", @"AXCell", @"AXLink" ]];
    leafBtnRoles = [NSSet setWithArray:@[ @"AXButton", @"AXRadioButton", @"AXCheckBox", @"AXMenuItem", @"AXLink" ]];
  });

  NSRect f = NSZeroRect;
  BOOL rawFrame = ACAXFrame(e, &f);
  // Prune off-screen scrolled subtrees in large Electron/web DOMs (skip containers with valid non-intersecting frames).
  if (rawFrame && f.size.width >= 4 && f.size.height >= 4 &&
      ![role isEqual:@"AXWindow"] && ![role isEqual:@"AXApplication"] && ![role isEqual:@"AXScrollArea"] &&
      !NSIntersectsRect(NSInsetRect(win, -40, -40), f)) {
    return;
  }

  BOOL hasFrame = rawFrame && f.size.width >= 6 && f.size.height >= 6 && NSContainsRect(win, f);
  BOOL isStdPress = [pressRoles containsObject:role];
  BOOL isCardGroup = NO;
  if (!isStdPress && hasFrame && ([role isEqual:@"AXGroup"] || [role isEqual:@"AXGenericElement"]) &&
      f.size.width >= 36 && f.size.height >= 16 && f.size.height <= 240 && f.size.width <= win.size.width * 0.95) {
    isCardGroup = THasPressAction(e);
  }

  if (hasFrame && (isStdPress || isCardGroup)) {
    NSString *t = [TText(e) stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
    // Web cards often put just "1" in aria-label/title and the real label in child AXStaticText nodes.
    if (!t.length || t.length <= 3) {
      NSMutableArray *parts = [NSMutableArray array];
      TChildText(e, 0, parts);
      if (parts.count) {
        if (t.length && ![parts.firstObject hasPrefix:t]) [parts insertObject:t atIndex:0];
        t = [parts componentsJoinedByString:@" "];
      }
    }
    if (t.length) {
      TOption *o = [TOption new];
      o.text = [t stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
      o.frame = f;
      o.element = (__bridge id)e;
      [buttons addObject:@{@"o" : o, @"role" : isCardGroup ? @"AXGroupPress" : role}];
    }
  } else if (hasFrame && !insideLeafBtn && ([role isEqual:@"AXStaticText"] || [role isEqual:@"AXHeading"])) {
    NSString *t = [TText(e) stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
    if (!t.length && [role isEqual:@"AXHeading"]) {
      NSMutableArray *parts = [NSMutableArray array];
      TChildText(e, 0, parts);
      t = [parts componentsJoinedByString:@" "];
    }
    if (t.length >= 4) [texts addObject:@{@"t" : t, @"f" : [NSValue valueWithRect:f], @"role" : role}];
  }

  if (textAreas && hasFrame && ([role isEqual:@"AXTextArea"] || [role isEqual:@"AXTextField"])) {
    BOOL isTerm = TIsTerminalTextArea(e);
    BOOL isBottomInput = (f.size.width >= 120 && f.origin.y >= win.origin.y + win.size.height * 0.45);
    BOOL isCodeSurface = (!isTerm && f.size.width >= 240 && f.size.height >= 120);
    if (captureAllTextAreas || isTerm || isBottomInput || isCodeSurface) {
      NSString *desc = ACAXString(e, kAXDescriptionAttribute) ?: @"";
      NSString *ph = ACAXString(e, kAXPlaceholderValueAttribute) ?: @"";
      NSString *rd = ACAXString(e, kAXRoleDescriptionAttribute) ?: @"";
      NSString *meta = [NSString stringWithFormat:@"%@ %@ %@", desc, ph, rd].lowercaseString;
      [textAreas addObject:@{@"el" : (__bridge id)e, @"f" : [NSValue valueWithRect:f], @"role" : role,
                             @"term" : @(isTerm), @"meta" : meta}];
    }
  }

  BOOL nextInside = insideLeafBtn || [leafBtnRoles containsObject:role];
  CFTypeRef kids = NULL;
  if (AXUIElementCopyAttributeValue(e, kAXChildrenAttribute, &kids) == kAXErrorSuccess && kids && CFGetTypeID(kids) == CFArrayGetTypeID()) {
    for (CFIndex i = 0; i < CFArrayGetCount(kids) && i < 300; i++) {
      TWalk((AXUIElementRef)CFArrayGetValueAtIndex(kids, i), win, depth + 1, nextInside, buttons, texts, textAreas, captureAllTextAreas, skipSubtree, budget);
    }
  }
  if (kids) CFRelease(kids);
}

// Strip leading selection/cursor glyphs like "❯ ", "› ", "▸ ", "● ", "> ".
static NSString *TStripLeader(NSString *s, BOOL *hadCursor) {
  if (hadCursor) *hadCursor = NO;
  NSString *t = [s stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
  NSArray *glyphs = @[ @"❯", @"›", @"▸", @"▶", @"→", @"●", @"◉", @"•", @"○" ];
  for (NSString *g in glyphs) {
    if ([t hasPrefix:g]) {
      if (hadCursor) *hadCursor = YES;
      return [[t substringFromIndex:g.length] stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet];
    }
  }
  if ([t hasPrefix:@"> "] || [t hasPrefix:@">\t"]) {
    if (hadCursor) *hadCursor = YES;
    return [[t substringFromIndex:1] stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet];
  }
  return t;
}

// "1. Foo", "2) Bar", "(3) Baz", "[4] Qux", "1 - Foo", "1 Foo", "A. Qux": 1-based option number, or 0.
static int TNumberEx(NSString *s, NSString **rest, BOOL *isAlpha, BOOL *hadCursor) {
  if (isAlpha) *isAlpha = NO;
  NSString *clean = TStripLeader(s ?: @"", hadCursor);
  if (!clean.length) return 0;
  static NSRegularExpression *reNumPunct, *reNumSpace, *reAlphaPunct;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    reNumPunct = [NSRegularExpression regularExpressionWithPattern:@"^[\\(\\[]?([1-9])[\\)\\]\\.:\\-]\\s*(\\S.*)$"
                                                           options:NSRegularExpressionDotMatchesLineSeparators error:nil];
    reNumSpace = [NSRegularExpression regularExpressionWithPattern:@"^([1-9])\\s+(?:[\\-–—·]\\s*)?(\\S.*)$"
                                                           options:NSRegularExpressionDotMatchesLineSeparators error:nil];
    reAlphaPunct = [NSRegularExpression regularExpressionWithPattern:@"^[\\(\\[]?([A-Ha-h])[\\)\\]\\.:]\\s*(\\S.*)$"
                                                             options:NSRegularExpressionDotMatchesLineSeparators error:nil];
  });
  NSRange full = NSMakeRange(0, clean.length);
  NSTextCheckingResult *m = [reNumPunct firstMatchInString:clean options:0 range:full];
  if (!m) m = [reNumSpace firstMatchInString:clean options:0 range:full];
  if (m) {
    NSString *v = [clean substringWithRange:[m rangeAtIndex:1]];
    if (rest) *rest = [[clean substringWithRange:[m rangeAtIndex:2]] stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
    return [v characterAtIndex:0] - '0';
  }
  m = [reAlphaPunct firstMatchInString:clean options:0 range:full];
  if (m) {
    if (isAlpha) *isAlpha = YES;
    NSString *v = [[clean substringWithRange:[m rangeAtIndex:1]] uppercaseString];
    if (rest) *rest = [[clean substringWithRange:[m rangeAtIndex:2]] stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
    return [v characterAtIndex:0] - 'A' + 1;
  }
  return 0;
}

static int TNumber(NSString *s, NSString **rest) {
  return TNumberEx(s, rest, NULL, NULL);
}

// Trailing free-text options like "Other" or "Type something..." that coding agents append.
static BOOL TIsOtherPlaceholder(NSString *text) {
  NSString *l = [[text stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet] lowercaseString];
  while ([l hasSuffix:@"."] || [l hasSuffix:@"…"]) l = [l substringToIndex:l.length - 1];
  l = [l stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet];
  static NSSet *exact;
  static NSArray *prefixes;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    exact = [NSSet setWithArray:@[ @"other", @"custom", @"something else", @"type something", @"chat about this",
                                   @"type your own", @"type your answer", @"type a custom answer", @"enter custom",
                                   @"write your own", @"none of the above (type)" ]];
    prefixes = @[ @"type something", @"type your own", @"type a custom", @"enter a custom", @"other (type", @"other — type" ];
  });
  if ([exact containsObject:l]) return YES;
  for (NSString *p in prefixes) if ([l hasPrefix:p]) return YES;
  return NO;
}

static BOOL TIsGenericChromeButton(NSString *text) {
  NSString *l = [[text stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet] lowercaseString];
  static NSSet *chrome;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    chrome = [NSSet setWithArray:@[ @"submit", @"cancel", @"close", @"skip", @"dismiss", @"back", @"next", @"done",
                                    @"ok", @"copy", @"edit", @"save", @"retry", @"refresh", @"settings", @"help", @"more" ]];
  });
  return l.length < 2 || [chrome containsObject:l];
}

// Find the best question text directly above a cluster of options (respecting horizontal overlap).
static NSString *TFindQuestion(NSArray<TOption *> *opts, NSArray *texts, NSString **contextOut) {
  if (!opts.count) return nil;
  NSRect first = opts[0].frame;
  NSRect cluster = first;
  for (TOption *o in opts) cluster = NSUnionRect(cluster, o.frame);

  NSString *q = nil;
  CGFloat best = 1e9;
  NSMutableArray *safetyNearby = [NSMutableArray array];

  for (NSDictionary *t in texts) {
    NSRect f = [t[@"f"] rectValue];
    NSString *str = t[@"t"];
    CGFloat dy = first.origin.y - NSMaxY(f);
    if (dy < -6 || dy > 260) continue;
    // Must horizontally overlap or sit close to the option cluster (ignores unrelated editor panes).
    if (NSMaxX(f) < NSMinX(cluster) - 80 || NSMinX(f) > NSMaxX(cluster) + 80) continue;
    BOOL inside = NO;
    for (TOption *o in opts) {
      if (NSContainsRect(NSInsetRect(o.frame, -3, -3), f) || [o.text isEqual:str] || [o.text containsString:str]) {
        inside = YES;
        break;
      }
    }
    if (inside) continue;
    // Only capture immediately adjacent header lines (<= 90pt above) for safety context so
    // distant checklists/chat messages don't cause false permission blocks.
    if (dy <= 90) [safetyNearby addObject:@{@"t" : str, @"y" : @(f.origin.y)}];
    BOOL asks = [str hasSuffix:@"?"] || [str containsString:@"? "];
    CGFloat dx = fabs(NSMinX(f) - NSMinX(cluster));
    CGFloat score = dy + dx * 0.2 - (asks ? 180 : 0) - ([t[@"role"] isEqual:@"AXHeading"] ? 40 : 0);
    if (score < best) {
      best = score;
      q = str;
    }
  }
  if (contextOut) {
    [safetyNearby sortUsingComparator:^NSComparisonResult(NSDictionary *a, NSDictionary *b) { return [a[@"y"] compare:b[@"y"]]; }];
    NSMutableArray *ctxLines = [NSMutableArray array];
    NSUInteger start = safetyNearby.count > 4 ? safetyNearby.count - 4 : 0;
    for (NSUInteger i = start; i < safetyNearby.count; i++) [ctxLines addObject:safetyNearby[i][@"t"]];
    *contextOut = [ctxLines componentsJoinedByString:@" | "];
  }
  return q;
}

static BOOL TRoleIsStrongOption(NSString *role) {
  return [role isEqual:@"AXButton"] || [role isEqual:@"AXRadioButton"] || [role isEqual:@"AXGroupPress"] || [role isEqual:@"AXMenuItem"];
}

// Find one multiple-choice prompt among the window's pressable elements:
// 1) Spatially clustered numbered options 1..k or A..H (preferring active bottom-most prompt with a '?' question)
// 2) Spatially clustered AXRadioButtons
// 3) Unnumbered stacked choice cards directly under a '?' question
static NSDictionary *TFindChoice(NSArray *buttons, NSArray *texts) {
  // --- Strategy 1: Spatially clustered numbered options ---
  NSMutableArray *numbered = [NSMutableArray array];
  for (NSDictionary *b in buttons) {
    TOption *o = b[@"o"];
    NSString *rest = nil;
    BOOL isAlpha = NO;
    int n = TNumberEx(o.text, &rest, &isAlpha, NULL);
    if (!n || !rest.length) continue;
    // Skip duplicate outer/inner wrapper elements with the exact same bounds and number.
    BOOL dup = NO;
    for (NSUInteger i = 0; i < numbered.count; i++) {
      NSDictionary *ex = numbered[i];
      TOption *eo = ex[@"o"];
      if ([ex[@"n"] intValue] == n && [ex[@"alpha"] boolValue] == isAlpha &&
          fabs(eo.frame.origin.x - o.frame.origin.x) < 8 && fabs(eo.frame.origin.y - o.frame.origin.y) < 8 &&
          fabs(eo.frame.size.width - o.frame.size.width) < 16 && fabs(eo.frame.size.height - o.frame.size.height) < 12) {
        // Prefer real AXButton/AXRadioButton over AXGroupPress.
        if (TRoleIsStrongOption(b[@"role"]) && ![ex[@"role"] isEqual:@"AXButton"] && ![ex[@"role"] isEqual:@"AXRadioButton"]) {
          TOption *c = [TOption new];
          c.text = rest; c.frame = o.frame; c.element = o.element; c.digit = n;
          numbered[i] = @{@"o" : c, @"n" : @(n), @"alpha" : @(isAlpha), @"role" : b[@"role"]};
        }
        dup = YES;
        break;
      }
    }
    if (dup) continue;
    TOption *c = [TOption new];
    c.text = rest;
    c.frame = o.frame;
    c.element = o.element;
    c.digit = n;
    [numbered addObject:@{@"o" : c, @"n" : @(n), @"alpha" : @(isAlpha), @"role" : b[@"role"]}];
  }

  [numbered sortUsingComparator:^NSComparisonResult(NSDictionary *a, NSDictionary *b) {
    NSRect fa = ((TOption *)a[@"o"]).frame, fb = ((TOption *)b[@"o"]).frame;
    if (fabs(fa.origin.y - fb.origin.y) > 6) return fa.origin.y < fb.origin.y ? NSOrderedAscending : NSOrderedDescending;
    return fa.origin.x < fb.origin.x ? NSOrderedAscending : NSOrderedDescending;
  }];

  NSDictionary *bestChoice = nil;
  double bestScore = -1e9;

  for (NSDictionary *seed in numbered) {
    if ([seed[@"n"] intValue] != 1) continue;
    BOOL alpha = [seed[@"alpha"] boolValue];
    NSMutableArray<TOption *> *opts = [NSMutableArray arrayWithObject:seed[@"o"]];
    NSMutableArray<NSString *> *roles = [NSMutableArray arrayWithObject:seed[@"role"]];
    NSRect u = ((TOption *)seed[@"o"]).frame;

    for (int next = 2; next <= 9; next++) {
      TOption *prev = opts.lastObject;
      NSDictionary *bestCand = nil;
      double bestDist = 1e9;
      for (NSDictionary *cand in numbered) {
        if ([cand[@"n"] intValue] != next || [cand[@"alpha"] boolValue] != alpha) continue;
        TOption *co = cand[@"o"];
        NSRect cf = co.frame;
        CGFloat dy = cf.origin.y - prev.frame.origin.y;
        CGFloat dx = cf.origin.x - prev.frame.origin.x;
        BOOL stacked = (dy >= -4 && dy <= 160 && (fabs(dx) <= 160 || NSIntersectsRect(NSMakeRect(cf.origin.x, 0, cf.size.width, 1), NSMakeRect(prev.frame.origin.x, 0, prev.frame.size.width, 1))));
        BOOL inlineRow = (fabs(dy) <= 36 && dx >= 8 && dx <= 450);
        BOOL gridWrap = (dy >= 10 && dy <= 150 && NSUnionRect(u, cf).size.width <= 960);
        if (!stacked && !inlineRow && !gridWrap) continue;
        NSRect nu = NSUnionRect(u, cf);
        if (nu.size.height > 650 || nu.size.width > 960) continue;
        double dist = fabs(dy) + fabs(dx) * 0.35 + ([cand[@"role"] isEqual:roles.lastObject] ? 0 : 40);
        if (dist < bestDist) {
          bestDist = dist;
          bestCand = cand;
        }
      }
      if (!bestCand) break;
      TOption *picked = bestCand[@"o"];
      [opts addObject:picked];
      [roles addObject:bestCand[@"role"]];
      u = NSUnionRect(u, picked.frame);
    }

    if (opts.count < 2) continue;
    if (opts.count >= 3 && TIsOtherPlaceholder(opts.lastObject.text)) [opts removeLastObject];
    if (opts.count < 2) continue;

    NSString *ctx = nil;
    NSString *q = TFindQuestion(opts, texts, &ctx);
    double score = 0;
    if (q && ([q hasSuffix:@"?"] || [q containsString:@"? "])) score += 1000;
    else if (q.length) score += 300;
    if (TRoleIsStrongOption(roles[0])) score += 200;
    if (!alpha) score += 60;
    // Prefer lower on screen (newest prompt at the bottom of a chat pane).
    score += opts[0].frame.origin.y * 0.25;
    if (score > bestScore) {
      bestScore = score;
      bestChoice = @{@"question" : q ?: @"Which option?", @"options" : opts, @"context" : ctx ?: @""};
    }
  }
  if (bestChoice) return bestChoice;

  // --- Strategy 2: Spatially clustered AXRadioButtons ---
  NSMutableArray<TOption *> *radios = [NSMutableArray array];
  for (NSDictionary *b in buttons) if ([b[@"role"] isEqual:@"AXRadioButton"]) [radios addObject:b[@"o"]];
  [radios sortUsingComparator:^NSComparisonResult(TOption *a, TOption *b) {
    if (fabs(a.frame.origin.y - b.frame.origin.y) > 6) return a.frame.origin.y < b.frame.origin.y ? NSOrderedAscending : NSOrderedDescending;
    return a.frame.origin.x < b.frame.origin.x ? NSOrderedAscending : NSOrderedDescending;
  }];
  NSMutableArray<NSMutableArray<TOption *> *> *radioGroups = [NSMutableArray array];
  for (TOption *r in radios) {
    NSMutableArray<TOption *> *joined = nil;
    for (NSMutableArray<TOption *> *g in radioGroups) {
      TOption *last = g.lastObject;
      NSRect u = g[0].frame;
      for (TOption *o in g) u = NSUnionRect(u, o.frame);
      NSRect nu = NSUnionRect(u, r.frame);
      CGFloat dy = fabs(r.frame.origin.y - last.frame.origin.y);
      CGFloat dx = fabs(r.frame.origin.x - last.frame.origin.x);
      if ((dy <= 100 && dx <= 200) || (dy <= 24 && dx <= 400)) {
        if (nu.size.height <= 550 && nu.size.width <= 900) { joined = g; break; }
      }
    }
    if (joined) [joined addObject:r];
    else [radioGroups addObject:[NSMutableArray arrayWithObject:r]];
  }
  for (NSMutableArray<TOption *> *g in radioGroups) {
    if (g.count >= 3 && TIsOtherPlaceholder(g.lastObject.text)) [g removeLastObject];
    if (g.count < 2) continue;
    for (NSUInteger i = 0; i < g.count; i++) g[i].digit = (int)(i + 1);
    NSString *ctx = nil;
    NSString *q = TFindQuestion(g, texts, &ctx);
    double score = (q && [q hasSuffix:@"?"] ? 900 : 200) + g[0].frame.origin.y * 0.25;
    if (score > bestScore) {
      bestScore = score;
      bestChoice = @{@"question" : q ?: @"Which option?", @"options" : g, @"context" : ctx ?: @""};
    }
  }
  if (bestChoice) return bestChoice;

  // --- Strategy 3: Unnumbered stacked choice cards directly under a '?' question ---
  NSMutableArray<TOption *> *cardBtns = [NSMutableArray array];
  for (NSDictionary *b in buttons) {
    NSString *role = b[@"role"];
    if (![role isEqual:@"AXButton"] && ![role isEqual:@"AXGroupPress"]) continue;
    TOption *o = b[@"o"];
    if (o.frame.size.width < 120 || o.frame.size.height < 20 || o.frame.size.height > 150) continue;
    if (TIsGenericChromeButton(o.text)) continue;
    [cardBtns addObject:o];
  }
  [cardBtns sortUsingComparator:^NSComparisonResult(TOption *a, TOption *b) {
    return a.frame.origin.y < b.frame.origin.y ? NSOrderedAscending : NSOrderedDescending;
  }];
  for (NSDictionary *t in texts) {
    NSString *qstr = t[@"t"];
    if (qstr.length < 10 || qstr.length > 260) continue;
    if (![qstr hasSuffix:@"?"] && ![qstr containsString:@"? "]) continue;
    NSRect qf = [t[@"f"] rectValue];
    NSMutableArray<TOption *> *stack = [NSMutableArray array];
    for (TOption *o in cardBtns) {
      if (NSMaxX(o.frame) < NSMinX(qf) - 40 || NSMinX(o.frame) > NSMaxX(qf) + 40) continue;
      if (!stack.count) {
        CGFloat dy = o.frame.origin.y - NSMaxY(qf);
        if (dy >= -2 && dy <= 120) [stack addObject:o];
      } else {
        TOption *first = stack[0], *prev = stack.lastObject;
        CGFloat gap = o.frame.origin.y - NSMaxY(prev.frame);
        if (gap >= -2 && gap <= 26 && fabs(o.frame.origin.x - first.frame.origin.x) <= 14 &&
            fabs(o.frame.size.width - first.frame.size.width) <= 32) {
          [stack addObject:o];
          if (stack.count == 6) break;
        }
      }
    }
    if (stack.count >= 3 && TIsOtherPlaceholder(stack.lastObject.text)) [stack removeLastObject];
    if (stack.count < 2) continue;
    for (NSUInteger i = 0; i < stack.count; i++) stack[i].digit = (int)(i + 1);
    double score = 500 + stack[0].frame.origin.y * 0.25;
    if (score > bestScore) {
      bestScore = score;
      bestChoice = @{@"question" : qstr, @"options" : stack, @"context" : qstr};
    }
  }
  return bestChoice;
}

#pragma mark - Terminal prompt parsing

static NSString *TStripBoxBorders(NSString *line) {
  static NSRegularExpression *reAnsi;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    reAnsi = [NSRegularExpression regularExpressionWithPattern:@"\\x1B\\[[0-9;?]*[A-Za-z]" options:0 error:nil];
  });
  NSString *s = [reAnsi stringByReplacingMatchesInString:line options:0 range:NSMakeRange(0, line.length) withTemplate:@""];
  NSCharacterSet *borders = [NSCharacterSet characterSetWithCharactersInString:@"│┃║╭╮╰╯┌┐└┘─━═ "];
  NSString *trimmed = [s stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
  if ([trimmed hasPrefix:@"│"] || [trimmed hasPrefix:@"┃"] || [trimmed hasPrefix:@"║"]) {
    s = [trimmed substringFromIndex:1];
    if ([s hasSuffix:@"│"] || [s hasSuffix:@"┃"] || [s hasSuffix:@"║"]) s = [s substringToIndex:s.length - 1];
    return [s stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet];
  }
  if (![trimmed stringByTrimmingCharactersInSet:borders].length) return @"";
  return s;
}

static BOOL TIsTerminalFooter(NSString *line) {
  NSString *l = [[TStripBoxBorders(line) stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet] lowercaseString];
  if (!l.length) return YES;
  NSArray *hints = @[ @"enter to select", @"enter to confirm", @"enter to submit", @"to navigate", @"esc to cancel",
                      @"escape to cancel", @"press enter", @"↑/↓", @"↓/↑", @"arrow keys", @"select an option",
                      @"choose an option", @"enter choice", @"tab to", @"shift+tab", @"space to", @"type to filter" ];
  for (NSString *h in hints) if ([l containsString:h]) return YES;
  return NO;
}

static BOOL TIsShellPromptLine(NSString *line) {
  NSString *t = [line stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
  if (!t.length) return NO;
  static NSRegularExpression *reShell;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    reShell = [NSRegularExpression regularExpressionWithPattern:@"^[^\\s]+@[^\\s]+.*[\\$%#]\\s*.*$|^[\\$%]\\s+\\S+" options:0 error:nil];
  });
  return [reShell firstMatchInString:t options:0 range:NSMakeRange(0, t.length)] != nil;
}

static BOOL TBoundsForRange(AXUIElementRef textArea, NSRange range, NSRect areaFrame, NSRect win, NSRect *out) {
  if (!textArea || range.length == 0) return NO;
  CFRange cfr = CFRangeMake((CFIndex)range.location, (CFIndex)range.length);
  AXValueRef rv = AXValueCreate(kAXValueTypeCFRange, &cfr);
  if (!rv) return NO;
  CFTypeRef bv = NULL;
  BOOL ok = NO;
  if (AXUIElementCopyParameterizedAttributeValue(textArea, kAXBoundsForRangeParameterizedAttribute, rv, &bv) == kAXErrorSuccess && bv) {
    CGRect r;
    if (AXValueGetValue(bv, kAXValueTypeCGRect, &r) && r.size.width >= 4 && r.size.height >= 6 && r.size.height <= 120) {
      NSRect nr = NSRectFromCGRect(r);
      if (NSIntersectsRect(win, nr) && NSIntersectsRect(NSInsetRect(areaFrame, -4, -4), nr)) {
        nr.size.width = MIN(MAX(nr.size.width, 140), NSMaxX(areaFrame) - nr.origin.x - 4);
        *out = nr;
        ok = YES;
      }
    }
    CFRelease(bv);
  }
  CFRelease(rv);
  return ok;
}

// Parse a terminal AXTextArea buffer for an active Claude Code / Codex multiple-choice prompt.
// Supports both vertical lists (with optional subtitles) and horizontal inline lists ("❯ 1. Yes  2. No").
static NSDictionary *TParseTerminalText(NSString *rawText, NSRect areaFrame, AXUIElementRef textArea, NSRect win) {
  if (rawText.length < 8) return nil;
  NSUInteger base = rawText.length > 4500 ? rawText.length - 4500 : 0;
  NSString *tail = base ? [rawText substringFromIndex:base] : rawText;

  // Split into lines keeping exact UTF-16 ranges in rawText.
  NSMutableArray<NSDictionary *> *allLines = [NSMutableArray array];
  NSUInteger pos = 0;
  while (pos < tail.length) {
    NSRange nl = [tail rangeOfString:@"\n" options:0 range:NSMakeRange(pos, tail.length - pos)];
    NSUInteger end = nl.location == NSNotFound ? tail.length : nl.location;
    NSString *line = [tail substringWithRange:NSMakeRange(pos, end - pos)];
    if ([line hasSuffix:@"\r"]) line = [line substringToIndex:line.length - 1];
    NSString *clean = TStripBoxBorders(line);
    NSString *trimmed = [clean stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet];
    [allLines addObject:@{@"raw" : line, @"clean" : clean, @"trim" : trimmed, @"loc" : @(base + pos), @"len" : @(end - pos)}];
    pos = nl.location == NSNotFound ? tail.length : nl.location + 1;
  }

  // Keep only non-empty indices near the bottom (last 40 non-empty lines).
  NSMutableArray<NSNumber *> *nonEmpty = [NSMutableArray array];
  for (NSUInteger i = 0; i < allLines.count; i++) {
    if ([allLines[i][@"trim"] length] > 0) [nonEmpty addObject:@(i)];
  }
  if (nonEmpty.count < 1) return nil;
  NSUInteger startNE = nonEmpty.count > 40 ? nonEmpty.count - 40 : 0;
  NSUInteger windowStart = [nonEmpty[startNE] unsignedIntegerValue];
  NSUInteger lastNEIdx = [nonEmpty.lastObject unsignedIntegerValue];

  // --- Check for horizontal inline prompt near the bottom (e.g., "❯ 1. Yes  2. No") ---
  static NSRegularExpression *reInlineSplit;
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    reInlineSplit = [NSRegularExpression regularExpressionWithPattern:@"(?:^|\\s{2,}|\\t)(?:[❯›▸▶→●◉>]\\s*)?([1-9])[.)]\\s+" options:0 error:nil];
  });
  for (NSInteger ne = (NSInteger)nonEmpty.count - 1; ne >= (NSInteger)startNE && (NSInteger)nonEmpty.count - 1 - ne <= 6; ne--) {
    NSUInteger li = [nonEmpty[ne] unsignedIntegerValue];
    NSString *trim = allLines[li][@"trim"];
    if (TIsShellPromptLine(trim)) break;
    BOOL hasFooterBelow = NO;
    BOOL shellBelow = NO;
    for (NSInteger k = ne + 1; k < (NSInteger)nonEmpty.count; k++) {
      NSString *below = allLines[[nonEmpty[k] unsignedIntegerValue]][@"trim"];
      if (TIsShellPromptLine(below)) { shellBelow = YES; break; }
      if (TIsTerminalFooter(below)) hasFooterBelow = YES;
    }
    if (shellBelow) continue;

    BOOL lineCursor = NO;
    TStripLeader(trim, &lineCursor);
    NSArray<NSTextCheckingResult *> *ms = [reInlineSplit matchesInString:trim options:0 range:NSMakeRange(0, trim.length)];
    if (ms.count >= 2 && (lineCursor || hasFooterBelow)) {
      NSMutableArray<TOption *> *opts = [NSMutableArray array];
      BOOL seqOk = YES;
      NSUInteger lineLoc = [allLines[li][@"loc"] unsignedIntegerValue];
      NSUInteger lineLen = [allLines[li][@"len"] unsignedIntegerValue];
      NSRect baseRect = NSZeroRect;
      BOOL hasBase = TBoundsForRange(textArea, NSMakeRange(lineLoc, lineLen), areaFrame, win, &baseRect);
      if (!hasBase) {
        CGFloat y = MIN(NSMaxY(areaFrame) - 42, NSMaxY(win) - 42);
        baseRect = NSMakeRect(areaFrame.origin.x + 20, MAX(areaFrame.origin.y + 20, y), MIN(areaFrame.size.width - 40, 560), 22);
      }
      for (NSUInteger i = 0; i < ms.count; i++) {
        int num = [[trim substringWithRange:[ms[i] rangeAtIndex:1]] intValue];
        if (num != (int)(i + 1)) { seqOk = NO; break; }
        NSUInteger textStart = NSMaxRange(ms[i].range);
        NSUInteger textEnd = (i + 1 < ms.count) ? ms[i + 1].range.location : trim.length;
        NSString *optText = [[trim substringWithRange:NSMakeRange(textStart, textEnd - textStart)] stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet];
        if (!optText.length) { seqOk = NO; break; }
        TOption *o = [TOption new];
        o.text = optText;
        o.digit = num;
        o.isTerminal = YES;
        o.element = (__bridge id)textArea;
        CGFloat segW = baseRect.size.width / ms.count;
        o.frame = NSMakeRect(baseRect.origin.x + i * segW, baseRect.origin.y, MAX(segW - 4, 40), baseRect.size.height);
        [opts addObject:o];
      }
      if (seqOk && opts.count >= 2) {
        if (opts.count >= 3 && TIsOtherPlaceholder(opts.lastObject.text)) [opts removeLastObject];
        // Gather question & context lines immediately above.
        NSString *q = nil;
        NSMutableArray *ctx = [NSMutableArray array];
        for (NSInteger p = ne - 1; p >= (NSInteger)startNE && ctx.count < 6; p--) {
          NSString *pt = allLines[[nonEmpty[p] unsignedIntegerValue]][@"trim"];
          if (TIsShellPromptLine(pt)) break;
          [ctx insertObject:pt atIndex:0];
          if (!q && ([pt hasSuffix:@"?"] || [pt containsString:@"? "])) q = pt;
        }
        if (!q && ctx.count) q = ctx.lastObject;
        return @{@"question" : q ?: @"Which option?", @"options" : opts, @"context" : [ctx componentsJoinedByString:@" | "], @"terminal" : @YES};
      }
    }
  }

  // --- Check for vertical numbered option block at the bottom of the terminal ---
  // Scan bottom-up for the end of a numbered option sequence (allowing up to 6 trailing footer lines).
  NSMutableArray<NSDictionary *> *parsed = [NSMutableArray array];
  for (NSUInteger i = windowStart; i <= lastNEIdx; i++) {
    NSString *trim = allLines[i][@"trim"];
    if (!trim.length) continue;
    NSString *rest = nil;
    BOOL isAlpha = NO, hasCur = NO;
    int num = TNumberEx(trim, &rest, &isAlpha, &hasCur);
    if (num > 0 && !isAlpha && rest.length) {
      [parsed addObject:@{@"idx" : @(i), @"n" : @(num), @"rest" : rest, @"cur" : @(hasCur)}];
    }
  }
  if (parsed.count < 2) return nil;

  // Walk backwards from the newest numbered entry to build a consecutive 1..k sequence.
  for (NSInteger end = (NSInteger)parsed.count - 1; end >= 1; end--) {
    int k = [parsed[end][@"n"] intValue];
    if (k < 2) continue;
    NSUInteger lastOptLine = [parsed[end][@"idx"] unsignedIntegerValue];

    // Check trailing non-empty lines after the last option (must be at most 6 lines, no shell prompt).
    NSUInteger trailingCount = 0;
    BOOL hasFooter = NO, badTrailing = NO;
    for (NSUInteger j = lastOptLine + 1; j <= lastNEIdx; j++) {
      NSString *t = allLines[j][@"trim"];
      if (!t.length) continue;
      if (TIsShellPromptLine(t)) { badTrailing = YES; break; }
      if (TIsTerminalFooter(t)) hasFooter = YES;
      trailingCount++;
      if (trailingCount > 6) { badTrailing = YES; break; }
    }
    if (badTrailing) continue;

    // Collect options k down to 1 in reverse.
    NSMutableArray<NSDictionary *> *seq = [NSMutableArray arrayWithObject:parsed[end]];
    int want = k - 1;
    NSUInteger prevLine = lastOptLine;
    for (NSInteger p = end - 1; p >= 0 && want >= 1; p--) {
      int pn = [parsed[p][@"n"] intValue];
      NSUInteger pl = [parsed[p][@"idx"] unsignedIntegerValue];
      if (pn == want && prevLine - pl <= 4) {
        [seq insertObject:parsed[p] atIndex:0];
        prevLine = pl;
        want--;
      }
    }
    if (want != 0) continue;

    BOOL anyCursor = NO;
    for (NSDictionary *item in seq) if ([item[@"cur"] boolValue]) anyCursor = YES;
    // Active prompt gate: require a cursor indicator (❯/›/▸/>) OR a TUI navigation footer!
    if (!anyCursor && !hasFooter) continue;

    // Build TOption list, attaching 1 indented subtitle line if present right below each option.
    NSMutableArray<TOption *> *opts = [NSMutableArray array];
    for (NSUInteger i = 0; i < seq.count; i++) {
      NSUInteger li = [seq[i][@"idx"] unsignedIntegerValue];
      NSUInteger nextOptLi = (i + 1 < seq.count) ? [seq[i + 1][@"idx"] unsignedIntegerValue] : MIN(allLines.count, li + 2);
      NSString *optText = seq[i][@"rest"];
      if (li + 1 < nextOptLi && li + 1 < allLines.count) {
        NSString *subClean = allLines[li + 1][@"clean"];
        NSString *subTrim = allLines[li + 1][@"trim"];
        if (subTrim.length && !TIsTerminalFooter(subTrim) && !TIsShellPromptLine(subTrim) &&
            ([subClean hasPrefix:@"  "] || [subClean hasPrefix:@"\t"])) {
          optText = [NSString stringWithFormat:@"%@ — %@", optText, subTrim];
        }
      }
      TOption *o = [TOption new];
      o.text = optText;
      o.digit = [seq[i][@"n"] intValue];
      o.isTerminal = YES;
      o.element = (__bridge id)textArea;
      NSRange lineRange = NSMakeRange([allLines[li][@"loc"] unsignedIntegerValue], [allLines[li][@"len"] unsignedIntegerValue]);
      NSRect r = NSZeroRect;
      if (!TBoundsForRange(textArea, lineRange, areaFrame, win, &r)) {
        CGFloat totalH = seq.count * 26.0;
        CGFloat baseY = MAX(areaFrame.origin.y + 40, MIN(NSMaxY(areaFrame) - totalH - 36, NSMaxY(win) - totalH - 36));
        r = NSMakeRect(areaFrame.origin.x + 24, baseY + i * 26.0, MIN(areaFrame.size.width - 48, 420), 22);
      }
      o.frame = r;
      [opts addObject:o];
    }

    if (opts.count >= 3 && TIsOtherPlaceholder(opts.lastObject.text)) [opts removeLastObject];
    if (opts.count < 2) continue;

    // Extract question & safety context lines immediately above option 1.
    NSUInteger firstOptLine = [seq[0][@"idx"] unsignedIntegerValue];
    NSString *q = nil;
    NSMutableArray *ctx = [NSMutableArray array];
    NSInteger blankGap = 0;
    for (NSInteger j = (NSInteger)firstOptLine - 1; j >= (NSInteger)windowStart && ctx.count < 6; j--) {
      NSString *t = allLines[j][@"trim"];
      if (!t.length) {
        blankGap++;
        if (blankGap > 2 && ctx.count > 0) break;
        continue;
      }
      if (TIsShellPromptLine(t)) break;
      [ctx insertObject:t atIndex:0];
      if (!q && ([t hasSuffix:@"?"] || [t containsString:@"? "])) q = t;
    }
    if (!q && ctx.count) q = ctx.lastObject;
    return @{@"question" : q ?: @"Which option?", @"options" : opts, @"context" : [ctx componentsJoinedByString:@" | "], @"terminal" : @YES};
  }
  return nil;
}

#pragma mark - Safety rule 1 (never auto-click permission prompts)

// Prompts that ask for permission are never clicked by the cursors.
// Safety rule 1: when unsure, add words, never remove them.
static BOOL TNeedsPersonWithContext(NSString *question, NSArray<TOption *> *opts, NSString *context) {
  NSMutableString *all = [NSMutableString stringWithFormat:@"%@ | %@", (question ?: @"").lowercaseString, (context ?: @"").lowercaseString];
  for (TOption *o in opts) [all appendFormat:@" | %@", o.text.lowercaseString];
  NSArray *words = @[
    // Core permission words (never remove)
    @"allow", @"permission", @"approve", @"deny", @"run ", @"run this", @"execute", @"command", @"delete", @"remove",
    @"trust", @"access", @"don't ask", @"do not ask", @"always", @"proceed", @"overwrite", @"sudo", @"install",
    @"push", @"deploy", @"force", @"reset", @"discard", @"bypass", @"credentials", @"password", @"pay",
    // Extra coding-agent & terminal permission guards
    @"run?", @"do you want to", @"would you like to run", @"during this session", @"yes, and", @"tell claude",
    @"tell codex", @"edit file", @"write file", @"create file", @"delete file", @"modify file", @"run command",
    @"bash", @"shell command", @"authorize", @"grant", @"reject", @"confirm", @"sandbox", @"escalat",
    @"secret", @"api key", @"billing", @"purchase", @"rm -", @"rm "
  ];
  for (NSString *w in words) if ([all containsString:w]) return YES;
  return NO;
}

static BOOL TNeedsPerson(NSString *question, NSArray<TOption *> *opts) {
  return TNeedsPersonWithContext(question, opts, nil);
}

#pragma mark - Sending a digit key to a terminal (Safety rules 1-3)

static BOOL TSendDigitToPid(pid_t pid, int digit) {
  if (digit < 1 || digit > 9) return NO;
  static const CGKeyCode kDigitCodes[10] = {
    kVK_ANSI_0, kVK_ANSI_1, kVK_ANSI_2, kVK_ANSI_3, kVK_ANSI_4,
    kVK_ANSI_5, kVK_ANSI_6, kVK_ANSI_7, kVK_ANSI_8, kVK_ANSI_9
  };
  CGEventSourceRef src = CGEventSourceCreate(kCGEventSourceStateHIDSystemState);
  CGKeyCode code = kDigitCodes[digit];
  UniChar ch = (UniChar)('0' + digit);
  CGEventRef down = CGEventCreateKeyboardEvent(src, code, true);
  CGEventRef up = CGEventCreateKeyboardEvent(src, code, false);
  BOOL ok = NO;
  if (down && up) {
    CGEventKeyboardSetUnicodeString(down, 1, &ch);
    CGEventKeyboardSetUnicodeString(up, 1, &ch);
    CGEventPostToPid(pid, down);
    usleep(18000);
    CGEventPostToPid(pid, up);
    ok = YES;
  }
  if (down) CFRelease(down);
  if (up) CFRelease(up);
  if (src) CFRelease(src);
  return ok;
}

// Safety Rule 5 (defense in depth in ObjC shell): never write into any Zeus repo.
static BOOL TIsZeusRepo(NSString *repo) {
  for (NSString *seg in [repo.lowercaseString componentsSeparatedByString:@"/"]) {
    if ([seg isEqual:@"zeus"] || [seg hasPrefix:@"zeus-"] || [seg hasSuffix:@"-zeus"]) return YES;
  }
  return NO;
}

// Map ASCII alphanumerics/whitespace to real macOS CGKeyCodes so Electron (VS Code, Antigravity,
// Cursor, Grok IDE), GPUI (Zed), and JVM/AWT (JetBrains IDEs) all accept live typing cleanly.
// Uses 0xFFFF (not 0/kVK_ANSI_A) for non-table symbols so AWT/GPUI never ghost an 'a'.
static void TKeyCodeForUniChar(UniChar ch, CGKeyCode *codeOut, CGEventFlags *flagsOut) {
  CGKeyCode code = 0xFFFF;
  CGEventFlags flags = 0;
  if (ch == '\n' || ch == '\r') { code = kVK_Return; }
  else if (ch == '\t') { code = kVK_Tab; }
  else if (ch == ' ') { code = kVK_Space; }
  else if (ch >= 'a' && ch <= 'z') {
    static const CGKeyCode kLower[26] = {
      kVK_ANSI_A, kVK_ANSI_B, kVK_ANSI_C, kVK_ANSI_D, kVK_ANSI_E, kVK_ANSI_F, kVK_ANSI_G,
      kVK_ANSI_H, kVK_ANSI_I, kVK_ANSI_J, kVK_ANSI_K, kVK_ANSI_L, kVK_ANSI_M, kVK_ANSI_N,
      kVK_ANSI_O, kVK_ANSI_P, kVK_ANSI_Q, kVK_ANSI_R, kVK_ANSI_S, kVK_ANSI_T, kVK_ANSI_U,
      kVK_ANSI_V, kVK_ANSI_W, kVK_ANSI_X, kVK_ANSI_Y, kVK_ANSI_Z
    };
    code = kLower[ch - 'a'];
  } else if (ch >= 'A' && ch <= 'Z') {
    static const CGKeyCode kUpper[26] = {
      kVK_ANSI_A, kVK_ANSI_B, kVK_ANSI_C, kVK_ANSI_D, kVK_ANSI_E, kVK_ANSI_F, kVK_ANSI_G,
      kVK_ANSI_H, kVK_ANSI_I, kVK_ANSI_J, kVK_ANSI_K, kVK_ANSI_L, kVK_ANSI_M, kVK_ANSI_N,
      kVK_ANSI_O, kVK_ANSI_P, kVK_ANSI_Q, kVK_ANSI_R, kVK_ANSI_S, kVK_ANSI_T, kVK_ANSI_U,
      kVK_ANSI_V, kVK_ANSI_W, kVK_ANSI_X, kVK_ANSI_Y, kVK_ANSI_Z
    };
    code = kUpper[ch - 'A'];
    flags = kCGEventFlagMaskShift;
  } else if (ch >= '0' && ch <= '9') {
    static const CGKeyCode kNums[10] = {
      kVK_ANSI_0, kVK_ANSI_1, kVK_ANSI_2, kVK_ANSI_3, kVK_ANSI_4,
      kVK_ANSI_5, kVK_ANSI_6, kVK_ANSI_7, kVK_ANSI_8, kVK_ANSI_9
    };
    code = kNums[ch - '0'];
  }
  if (codeOut) *codeOut = code;
  if (flagsOut) *flagsOut = flags;
}

static BOOL TPostCharToPid(CGEventSourceRef src, pid_t pid, UniChar ch, BOOL shiftNewline) {
  if (pid <= 0) return NO;
  CGKeyCode code = 0xFFFF;
  CGEventFlags flags = 0;
  TKeyCodeForUniChar(ch, &code, &flags);
  if (ch == '\n' || ch == '\r') {
    if (shiftNewline) flags = kCGEventFlagMaskShift;
  }
  CGEventRef down = CGEventCreateKeyboardEvent(src, code, true);
  CGEventRef up = CGEventCreateKeyboardEvent(src, code, false);
  BOOL ok = NO;
  if (down && up) {
    if (flags) {
      CGEventSetFlags(down, flags);
      CGEventSetFlags(up, flags);
    }
    if (ch != '\n' && ch != '\r' && ch != '\t') {
      CGEventKeyboardSetUnicodeString(down, 1, &ch);
      CGEventKeyboardSetUnicodeString(up, 1, &ch);
    }
    CGEventPostToPid(pid, down);
    CGEventPostToPid(pid, up);
    ok = YES;
  }
  if (down) CFRelease(down);
  if (up) CFRelease(up);
  return ok;
}

static BOOL TSendReturnToPid(pid_t pid) {
  if (pid <= 0) return NO;
  CGEventSourceRef src = CGEventSourceCreate(kCGEventSourceStateHIDSystemState);
  BOOL ok = TPostCharToPid(src, pid, '\n', NO);
  if (src) CFRelease(src);
  return ok;
}

// Detect the active code editor's chat composer across VS Code (Copilot/Cline/Claude), Antigravity,
// Cursor, JetBrains AI/Junie, Zed Agent Panel, and Grok IDE — strictly inside `win`.
static NSDictionary *TFindChatComposer(NSArray *buttons, NSArray *textAreas, NSRect win) {
  TOption *sendBtn = nil;
  for (NSDictionary *b in buttons) {
    TOption *o = b[@"o"];
    NSString *l = [o.text.lowercaseString stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
    BOOL isSend = [l isEqual:@"send message"] || [l isEqual:@"send"] || [l isEqual:@"send prompt"] ||
                  [l isEqual:@"submit message"] || [l isEqual:@"submit"] || [l isEqual:@"send and dispatch"] ||
                  [l isEqual:@"ask copilot"] || [l isEqual:@"ask cursor"] || [l isEqual:@"ask grok"] ||
                  [l isEqual:@"ask ai"] || [l isEqual:@"assist"] || [l hasPrefix:@"send ("];
    if (isSend) {
      if (o.frame.origin.y >= win.origin.y + win.size.height * 0.45 && NSContainsRect(NSInsetRect(win, -2, -2), o.frame)) {
        if (!sendBtn || o.frame.origin.y > sendBtn.frame.origin.y) sendBtn = o;
      }
    }
  }
  if (sendBtn) {
    NSDictionary *bestInput = nil;
    CGFloat bestDist = 1e9;
    for (NSDictionary *ta in textAreas) {
      if ([ta[@"term"] boolValue]) continue;
      NSRect af = [ta[@"f"] rectValue];
      if (af.size.width < 110 || !NSContainsRect(NSInsetRect(win, -2, -2), af)) continue;
      CGFloat dy = fabs(NSMidY(af) - NSMidY(sendBtn.frame));
      if (dy <= 160 && af.origin.x <= sendBtn.frame.origin.x + 30) {
        CGFloat d = dy + fabs(NSMaxX(af) - NSMinX(sendBtn.frame)) * 0.25;
        if (d < bestDist) { bestDist = d; bestInput = ta; }
      }
    }
    NSRect inputFrame = bestInput
        ? [bestInput[@"f"] rectValue]
        : NSMakeRect(MAX(win.origin.x + 40, NSMinX(sendBtn.frame) - 420), MAX(win.origin.y + 40, NSMinY(sendBtn.frame) - 18), 380, 40);
    NSMutableDictionary *out = [@{@"send" : sendBtn, @"inputFrame" : [NSValue valueWithRect:inputFrame], @"useReturn" : @NO} mutableCopy];
    if (bestInput[@"el"]) out[@"inputEl"] = bestInput[@"el"];
    return out;
  }

  // Fallback for IDEs (Zed Agent Panel, JetBrains AI, Cursor, Grok IDE) whose chat input submits on Return
  // without exposing a separate AX Send button.
  NSDictionary *chatInput = nil;
  for (NSDictionary *ta in textAreas) {
    if ([ta[@"term"] boolValue]) continue;
    NSRect af = [ta[@"f"] rectValue];
    if (af.size.width < 120 || af.size.height > 260 || af.origin.y < win.origin.y + win.size.height * 0.55) continue;
    if (!NSContainsRect(NSInsetRect(win, -2, -2), af)) continue;
    NSString *meta = ta[@"meta"] ?: @"";
    if ([meta containsString:@"chat"] || [meta containsString:@"ask"] || [meta containsString:@"message"] ||
        [meta containsString:@"prompt"] || [meta containsString:@"agent"] || [meta containsString:@"copilot"] ||
        [meta containsString:@"cursor"] || [meta containsString:@"grok"] || [meta containsString:@"assistant"] ||
        [meta containsString:@"junie"]) {
      if (!chatInput || af.origin.y > [chatInput[@"f"] rectValue].origin.y) chatInput = ta;
    }
  }
  if (!chatInput) return nil;
  NSMutableDictionary *out = [@{@"inputFrame" : chatInput[@"f"], @"useReturn" : @YES} mutableCopy];
  if (chatInput[@"el"]) out[@"inputEl"] = chatInput[@"el"];
  return out;
}

// Detect the active code editing pane inside VS Code, Antigravity, JetBrains IDEs, Zed, Cursor, or Grok IDE.
static NSDictionary *TFindCodeSurface(NSArray *textAreas, NSRect win, NSDictionary *chatComposer) {
  NSRect chatRect = chatComposer ? [chatComposer[@"inputFrame"] rectValue] : NSZeroRect;
  NSDictionary *best = nil;
  double bestScore = -1e9;
  for (NSDictionary *ta in textAreas) {
    if ([ta[@"term"] boolValue]) continue;
    NSRect af = [ta[@"f"] rectValue];
    if (af.size.width < 220 || af.size.height < 110) continue;
    if (!NSContainsRect(NSInsetRect(win, -2, -2), af)) continue;
    if (!NSIsEmptyRect(chatRect) && NSIntersectsRect(NSInsetRect(chatRect, -4, -4), af) && af.size.height < 220) continue;
    NSString *meta = ta[@"meta"] ?: @"";
    if ([meta containsString:@"chat"] || [meta containsString:@"search"] || [meta containsString:@"find"]) continue;
    double area = (double)(af.size.width * af.size.height);
    double bonus = ([meta containsString:@"editor"] || [meta containsString:@"code"] || [meta containsString:@"monaco"] ||
                    [meta containsString:@"document"] || [meta containsString:@"source"]) ? 400000.0 : 0.0;
    double score = area + bonus;
    if (score > bestScore) {
      bestScore = score;
      best = ta;
    }
  }
  if (best) {
    NSMutableDictionary *out = [@{@"frame" : best[@"f"]} mutableCopy];
    if (best[@"el"]) out[@"el"] = best[@"el"];
    return out;
  }
  // Fallback for GPU-rendered editors (e.g. Zed GPUI) that may not expose an AXTextArea for the buffer:
  // target the main editor canvas region strictly inside `win`.
  if (win.size.width >= 400 && win.size.height >= 260) {
    NSRect canvas = NSMakeRect(win.origin.x + win.size.width * 0.22, win.origin.y + 90,
                               win.size.width * 0.52, win.size.height - 160);
    return @{@"frame" : [NSValue valueWithRect:canvas], @"fallback" : @YES};
  }
  return nil;
}

#pragma mark - The bubble

@interface TBubble : NSPanel
@property(strong) NSTextField *label;
- (void)show:(NSAttributedString *)text near:(NSPoint)cgPoint inWindow:(NSRect)win;
@end

// Clean 1-line Live Activity sanitizer: collapses newlines/backticks, strips temp `/var/folders/...` paths,
// and trims cleanly to `maxLen` so cards stay sleek and never overflow into walls of text.
static NSString *TCompactLine(NSString *s, NSUInteger maxLen) {
  if (!s.length) return @"";
  NSString *clean = [[s stringByReplacingOccurrencesOfString:@"\n" withString:@" "]
                        stringByReplacingOccurrencesOfString:@"\r" withString:@" "];
  clean = [clean stringByReplacingOccurrencesOfString:@"`" withString:@""];
  NSRange tmpR = [clean rangeOfString:@"/var/folders/"];
  if (tmpR.location != NSNotFound) {
    clean = [[clean substringToIndex:tmpR.location] stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet];
    if (!clean.length) clean = @"Patch conflict";
  }
  while ([clean containsString:@"  "]) clean = [clean stringByReplacingOccurrencesOfString:@"  " withString:@" "];
  clean = [clean stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
  if (clean.length > maxLen && maxLen > 2) {
    clean = [[[clean substringToIndex:maxLen - 1] stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet] stringByAppendingString:@"…"];
  }
  return clean;
}

@implementation TBubble
- (instancetype)init {
  self = [super initWithContentRect:NSMakeRect(0, 0, 336, 72) styleMask:NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel backing:NSBackingStoreBuffered defer:YES];
  self.opaque = NO;
  self.backgroundColor = NSColor.clearColor;
  self.hasShadow = YES;
  self.ignoresMouseEvents = YES;
  self.level = NSStatusWindowLevel;
  self.hidesOnDeactivate = NO;
  self.releasedWhenClosed = NO;
  self.collectionBehavior = NSWindowCollectionBehaviorMoveToActiveSpace | NSWindowCollectionBehaviorFullScreenAuxiliary | NSWindowCollectionBehaviorIgnoresCycle;
  NSView *bg = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, 336, 72)];
  bg.wantsLayer = YES;
  bg.layer.backgroundColor = [NSColor colorWithSRGBRed:0.07 green:0.08 blue:0.10 alpha:0.93].CGColor;
  bg.layer.cornerRadius = 14;
  bg.layer.borderWidth = 1;
  bg.layer.borderColor = [NSColor colorWithWhite:1 alpha:0.12].CGColor;
  self.contentView = bg;
  self.label = [NSTextField wrappingLabelWithString:@""];
  self.label.frame = NSMakeRect(12, 10, 312, 52);
  self.label.textColor = NSColor.whiteColor;
  [bg addSubview:self.label];
  return self;
}

- (void)show:(NSAttributedString *)text near:(NSPoint)cg inWindow:(NSRect)win {
  self.label.attributedStringValue = text;
  NSSize s = [self.label sizeThatFits:NSMakeSize(312, 260)];
  CGFloat h = MIN(220.0, ceil(s.height) + 20.0);
  self.label.frame = NSMakeRect(12, 10, 312, h - 20.0);
  CGFloat ph = PrimaryH();
  NSPoint p = NSMakePoint(cg.x, ph - cg.y);  // to Cocoa
  NSRect f = NSMakeRect(round(p.x), round(p.y - h), 336, h);
  NSScreen *scr = NSScreen.mainScreen;
  for (NSScreen *s2 in NSScreen.screens) if (NSPointInRect(p, s2.frame)) scr = s2;
  NSRect bounds = scr.visibleFrame;
  // Strictly clamp inside the active code IDE window so the overlay never pokes outside the IDE.
  if (win.size.width >= 352 && win.size.height >= h + 16) {
    NSRect winCocoa = NSMakeRect(win.origin.x, ph - NSMaxY(win), win.size.width, win.size.height);
    NSRect inter = NSIntersectionRect(bounds, winCocoa);
    if (inter.size.width >= 352 && inter.size.height >= h + 16) bounds = inter;
    else bounds = winCocoa;
  }
  if (NSMaxX(f) > NSMaxX(bounds) - 8) f.origin.x = NSMaxX(bounds) - f.size.width - 8;
  if (f.origin.x < bounds.origin.x + 8) f.origin.x = bounds.origin.x + 8;
  if (f.origin.y < bounds.origin.y + 8) f.origin.y = bounds.origin.y + 8;
  if (NSMaxY(f) > NSMaxY(bounds) - 8) f.origin.y = NSMaxY(bounds) - f.size.height - 8;
  [self setFrame:f display:YES];
  if (!self.isVisible) {
    self.alphaValue = 0;
    [self orderFrontRegardless];
  }
  [NSAnimationContext runAnimationGroup:^(NSAnimationContext *c) { c.duration = 0.2; self.animator.alphaValue = 1; }];
}
@end

// Live Changes Viewer: compact click-through dark glass card showing crisp syntax-colored +/- lines
// while native IDE side-by-side diffs open in VS Code / Cursor / Antigravity / JetBrains / Grok IDE.
@interface TDiffPanel : NSPanel
@property(strong) NSTextField *label;
+ (NSAttributedString *)formatDiff:(NSString *)patch title:(NSString *)title agent:(NSString *)agent added:(NSInteger)added removed:(NSInteger)removed;
- (void)showDiff:(NSString *)patch title:(NSString *)title agent:(NSString *)agent added:(NSInteger)added removed:(NSInteger)removed inWindow:(NSRect)win;
@end

@implementation TDiffPanel
- (instancetype)init {
  self = [super initWithContentRect:NSMakeRect(0, 0, 440, 100) styleMask:NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel backing:NSBackingStoreBuffered defer:YES];
  self.opaque = NO;
  self.backgroundColor = NSColor.clearColor;
  self.hasShadow = YES;
  self.ignoresMouseEvents = YES;
  self.level = NSStatusWindowLevel;
  self.hidesOnDeactivate = NO;
  self.releasedWhenClosed = NO;
  self.collectionBehavior = NSWindowCollectionBehaviorMoveToActiveSpace | NSWindowCollectionBehaviorFullScreenAuxiliary | NSWindowCollectionBehaviorIgnoresCycle;
  NSView *bg = [[NSView alloc] initWithFrame:NSMakeRect(0, 0, 440, 100)];
  bg.wantsLayer = YES;
  bg.layer.backgroundColor = [NSColor colorWithSRGBRed:0.07 green:0.08 blue:0.10 alpha:0.94].CGColor;
  bg.layer.cornerRadius = 14;
  bg.layer.borderWidth = 1;
  bg.layer.borderColor = [NSColor colorWithWhite:1 alpha:0.14].CGColor;
  self.contentView = bg;
  self.label = [NSTextField wrappingLabelWithString:@""];
  self.label.frame = NSMakeRect(12, 10, 416, 80);
  self.label.textColor = NSColor.whiteColor;
  [bg addSubview:self.label];
  return self;
}

+ (NSAttributedString *)formatDiff:(NSString *)patch title:(NSString *)title agent:(NSString *)agent added:(NSInteger)added removed:(NSInteger)removed {
  NSMutableAttributedString *s = [NSMutableAttributedString new];
  NSFont *hdrFont = [NSFont systemFontOfSize:11.5 weight:NSFontWeightSemibold];
  NSFont *statFont = [NSFont monospacedDigitSystemFontOfSize:11 weight:NSFontWeightBold];
  NSFont *mono = [NSFont monospacedSystemFontOfSize:10.5 weight:NSFontWeightRegular];
  if (agent.length) {
    NSColor *dot = ACColors(AgentColors(agent)).firstObject ?: NSColor.whiteColor;
    [s appendAttributedString:[[NSAttributedString alloc] initWithString:@"● " attributes:@{NSForegroundColorAttributeName : dot, NSFontAttributeName : hdrFont}]];
  }
  [s appendAttributedString:[[NSAttributedString alloc] initWithString:TCompactLine(title ?: @"Live changes", 42) attributes:@{NSForegroundColorAttributeName : NSColor.whiteColor, NSFontAttributeName : hdrFont}]];
  if (added > 0 || removed > 0) {
    [s appendAttributedString:[[NSAttributedString alloc] initWithString:@"  " attributes:@{NSFontAttributeName : statFont}]];
    [s appendAttributedString:[[NSAttributedString alloc] initWithString:[NSString stringWithFormat:@"+%ld", (long)added]
                                                              attributes:@{NSForegroundColorAttributeName : ACColor(@"#7EE787"), NSFontAttributeName : statFont}]];
    [s appendAttributedString:[[NSAttributedString alloc] initWithString:[NSString stringWithFormat:@" / -%ld", (long)removed]
                                                              attributes:@{NSForegroundColorAttributeName : ACColor(@"#FFA198"), NSFontAttributeName : statFont}]];
  }
  [s appendAttributedString:[[NSAttributedString alloc] initWithString:@"\n" attributes:@{NSFontAttributeName : mono}]];

  NSArray<NSString *> *lines = [patch ?: @"" componentsSeparatedByString:@"\n"];
  NSUInteger shown = 0;
  for (NSString *raw in lines) {
    if (shown >= 10) {
      [s appendAttributedString:[[NSAttributedString alloc] initWithString:@"… (open in IDE diff tab)"
                                                                attributes:@{NSForegroundColorAttributeName : [NSColor colorWithWhite:0.62 alpha:1], NSFontAttributeName : mono}]];
      break;
    }
    NSString *line = raw.length > 64 ? [[raw substringToIndex:63] stringByAppendingString:@"…"] : raw;
    NSColor *fg = ACColor(@"#C9D1D9");
    NSColor *bg = nil;
    if ([line hasPrefix:@"+++ b/"]) {
      line = [line substringFromIndex:6];
      fg = ACColor(@"#E6EDF3");
    } else if ([line hasPrefix:@"@@"]) {
      fg = ACColor(@"#79C0FF");
    } else if ([line hasPrefix:@"+"]) {
      fg = ACColor(@"#7EE787");
      bg = [NSColor colorWithSRGBRed:0.18 green:0.63 blue:0.26 alpha:0.20];
    } else if ([line hasPrefix:@"-"]) {
      fg = ACColor(@"#FFA198");
      bg = [NSColor colorWithSRGBRed:0.97 green:0.32 blue:0.29 alpha:0.20];
    }
    NSMutableDictionary *attrs = [@{NSForegroundColorAttributeName : fg, NSFontAttributeName : mono} mutableCopy];
    if (bg) attrs[NSBackgroundColorAttributeName] = bg;
    [s appendAttributedString:[[NSAttributedString alloc] initWithString:[line stringByAppendingString:@"\n"] attributes:attrs]];
    shown++;
  }
  while (s.length && [s.string hasSuffix:@"\n"]) [s deleteCharactersInRange:NSMakeRange(s.length - 1, 1)];
  return s;
}

- (void)showDiff:(NSString *)patch title:(NSString *)title agent:(NSString *)agent added:(NSInteger)added removed:(NSInteger)removed inWindow:(NSRect)win {
  NSAttributedString *attr = [TDiffPanel formatDiff:patch title:title agent:agent added:added removed:removed];
  self.label.attributedStringValue = attr;
  CGFloat w = MIN(440.0, MAX(320.0, win.size.width - 40.0));
  NSSize s = [self.label sizeThatFits:NSMakeSize(w - 24.0, 220.0)];
  CGFloat h = MIN(220.0, ceil(s.height) + 20.0);
  self.label.frame = NSMakeRect(12, 10, w - 24.0, h - 20.0);

  // Anchor neatly near bottom-right of the active editor window (clamped strictly inside `win`).
  CGFloat ph = PrimaryH();
  CGFloat cgX = MAX(NSMinX(win) + 18.0, NSMaxX(win) - w - 18.0);
  CGFloat cgBottom = NSMaxY(win) - 24.0;
  NSPoint cocoaOrigin = NSMakePoint(round(cgX), round(ph - cgBottom));
  NSRect f = NSMakeRect(cocoaOrigin.x, cocoaOrigin.y, w, h);
  NSScreen *scr = NSScreen.mainScreen;
  for (NSScreen *s2 in NSScreen.screens) if (NSPointInRect(cocoaOrigin, s2.frame)) scr = s2;
  NSRect bounds = scr.visibleFrame;
  if (win.size.width >= w + 16 && win.size.height >= h + 16) {
    NSRect winCocoa = NSMakeRect(win.origin.x, ph - NSMaxY(win), win.size.width, win.size.height);
    NSRect inter = NSIntersectionRect(bounds, winCocoa);
    if (inter.size.width >= w + 16 && inter.size.height >= h + 16) bounds = inter;
    else bounds = winCocoa;
  }
  if (NSMaxX(f) > NSMaxX(bounds) - 8) f.origin.x = NSMaxX(bounds) - f.size.width - 8;
  if (f.origin.x < bounds.origin.x + 8) f.origin.x = bounds.origin.x + 8;
  if (f.origin.y < bounds.origin.y + 8) f.origin.y = bounds.origin.y + 8;
  if (NSMaxY(f) > NSMaxY(bounds) - 8) f.origin.y = NSMaxY(bounds) - f.size.height - 8;
  [self setFrame:f display:YES];
  if (!self.isVisible) {
    self.alphaValue = 0;
    [self orderFrontRegardless];
  }
  [NSAnimationContext runAnimationGroup:^(NSAnimationContext *c) { c.duration = 0.2; self.animator.alphaValue = 1; }];
}
@end

#pragma mark - App

typedef NS_ENUM(int, TState) { TIdle, TVoting, TArguing, TClicking, THeld, TSwarming };

// Per-cursor 2D kinematic body: smooth 120Hz ProMotion critically-damped spring-damper motion,
// C2-continuous target/arc easing, random free-roam inside the active code editor, and strict containment.
@interface TCursorBody : NSObject
@property NSPoint pos;          // current tip in CG coords
@property NSPoint vel;          // velocity (pt/s)
@property NSPoint target;       // desired tip in CG coords
@property NSPoint smoothTarget; // exponentially eased target (eliminates acceleration snaps)
@property double wanderUntil;   // CACurrentMediaTime() for next random roam target
@property double curveSign;     // +1 or -1 desired arc direction
@property double smoothCurve;   // exponentially eased arc direction
@property double phase;         // unique hover-breathing phase
@property double arriveDeadline;
@property BOOL initialized;
@property BOOL pinned;          // YES when aiming at a choice option, typing, or clicking; NO when roaming freely
@property BOOL clicking;        // YES when holding exact tip for click/type (no breathing jitter)
@property(copy) void (^onArrive)(void);
@end
@implementation TCursorBody
@end

static double TRandUnit(void) {
  return (double)arc4random_uniform(10000) / 10000.0;
}

static NSPoint TClampInWindow(NSPoint p, NSRect win) {
  if (win.size.width < 60 || win.size.height < 60) return p;
  CGFloat minX = NSMinX(win) + 18, maxX = NSMaxX(win) - 24;
  CGFloat minY = NSMinY(win) + 24, maxY = NSMaxY(win) - 24;
  p.x = MAX(minX, MIN(maxX, p.x));
  p.y = MAX(minY, MIN(maxY, p.y));
  return p;
}

// Clamp a cursor tip so the ENTIRE rendered cursor panel (arrow + name/status pill of size `sz`)
// stays 100% strictly inside the active code IDE window `win` — never overhanging right/bottom edges.
static NSPoint TClampTipForPanelSize(NSPoint tip, NSSize sz, NSRect win) {
  if (win.size.width < 60 || win.size.height < 60) return tip;
  CGFloat pad = 6.0;
  CGFloat minX = NSMinX(win) + kACTipX + pad;
  CGFloat maxX = NSMaxX(win) - MAX(24.0, sz.width - kACTipX) - pad;
  if (maxX < minX) {
    minX = NSMinX(win) + kACTipX;
    maxX = MAX(minX, NSMaxX(win) - 20.0);
  }
  CGFloat minY = NSMinY(win) + kACTipY + pad;
  CGFloat maxY = NSMaxY(win) - MAX(24.0, sz.height - kACTipY) - pad;
  if (maxY < minY) {
    minY = NSMinY(win) + kACTipY;
    maxY = MAX(minY, NSMaxY(win) - 20.0);
  }
  return NSMakePoint(MAX(minX, MIN(maxX, tip.x)), MAX(minY, MIN(maxY, tip.y)));
}

static NSPoint TRandomSpotInWindow(NSRect win, NSArray<NSValue *> *avoid) {
  CGFloat padL = MIN(72.0, win.size.width * 0.12);
  CGFloat padR = MIN(150.0, win.size.width * 0.22);
  CGFloat padT = MIN(84.0, win.size.height * 0.14);
  CGFloat padB = MIN(92.0, win.size.height * 0.16);
  CGFloat spanW = MAX(40.0, win.size.width - padL - padR);
  CGFloat spanH = MAX(40.0, win.size.height - padT - padB);
  NSPoint best = NSMakePoint(NSMinX(win) + padL + TRandUnit() * spanW, NSMinY(win) + padT + TRandUnit() * spanH);
  CGFloat bestMinDist = -1;
  for (int tries = 0; tries < 10; tries++) {
    NSPoint cand = NSMakePoint(NSMinX(win) + padL + TRandUnit() * spanW, NSMinY(win) + padT + TRandUnit() * spanH);
    CGFloat minD = 1e9;
    for (NSValue *v in avoid) {
      NSPoint o = v.pointValue;
      CGFloat d = hypot(cand.x - o.x, cand.y - o.y);
      if (d < minD) minD = d;
    }
    if (minD > bestMinDist) {
      bestMinDist = minD;
      best = cand;
    }
    if (minD >= 150.0) break;
  }
  return TClampInWindow(best, win);
}

// Integrate one framerate-independent (60-120Hz) smooth kinematic step for all three bodies inside `win`.
static void TStepKinematics(NSDictionary<NSString *, TCursorBody *> *bodies, NSRect win, double dt, double now, BOOL activeMotion) {
  if (win.size.width < 60 || win.size.height < 60) return;
  dt = MAX(0.001, MIN(0.033, dt));

  // Spawn any uninitialized or out-of-window cursors at distinct random places inside the code editor.
  NSMutableArray<NSValue *> *placed = [NSMutableArray array];
  for (int i = 0; i < 3; i++) {
    TCursorBody *b = bodies[kAgents[i]];
    if (b.initialized && NSPointInRect(b.pos, NSInsetRect(win, 6, 6))) [placed addObject:[NSValue valueWithPoint:b.pos]];
  }
  for (int i = 0; i < 3; i++) {
    TCursorBody *b = bodies[kAgents[i]];
    if (!b.initialized || !NSPointInRect(b.pos, NSInsetRect(win, -4, -4))) {
      b.pos = TRandomSpotInWindow(win, placed);
      b.vel = NSMakePoint((TRandUnit() - 0.5) * 24.0, (TRandUnit() - 0.5) * 24.0);
      b.target = TRandomSpotInWindow(win, placed);
      b.smoothTarget = b.pos;
      b.wanderUntil = now + 0.7 + i * 0.65 + TRandUnit() * 1.4;
      b.curveSign = (arc4random_uniform(2) == 0) ? 1.0 : -1.0;
      b.smoothCurve = b.curveSign;
      b.phase = TRandUnit() * M_PI * 2.0;
      b.initialized = YES;
      [placed addObject:[NSValue valueWithPoint:b.pos]];
    }
  }

  // Pick fresh roam waypoints once per outer tick when needed.
  for (int i = 0; i < 3; i++) {
    TCursorBody *b = bodies[kAgents[i]];
    if (!b.pinned) {
      CGFloat dToTarget = hypot(b.target.x - b.pos.x, b.target.y - b.pos.y);
      if (now >= b.wanderUntil || dToTarget < 24.0 || !NSPointInRect(b.target, NSInsetRect(win, 12, 12))) {
        NSMutableArray<NSValue *> *others = [NSMutableArray array];
        for (int j = 0; j < 3; j++) if (j != i) [others addObject:[NSValue valueWithPoint:bodies[kAgents[j]].target]];
        b.target = TRandomSpotInWindow(win, others);
        b.curveSign = (arc4random_uniform(2) == 0) ? 1.0 : -1.0;
        b.wanderUntil = now + (activeMotion ? 1.1 : 1.9) + TRandUnit() * (activeMotion ? 1.2 : 2.2);
      }
    } else {
      b.target = TClampInWindow(b.target, win);
    }
  }

  int substeps = (dt > 0.011) ? 2 : 1;
  double h = dt / (double)substeps;
  CGFloat padL = NSMinX(win) + 46.0, padR = NSMaxX(win) - MIN(210.0, win.size.width * 0.28);
  CGFloat padT = NSMinY(win) + 52.0, padB = NSMaxY(win) - MIN(76.0, win.size.height * 0.16);

  for (int step = 0; step < substeps; step++) {
    double subNow = now - dt + h * (double)(step + 1);
    for (int i = 0; i < 3; i++) {
      TCursorBody *b = bodies[kAgents[i]];

      NSPoint desired = b.target;
      // Drift-free subtle breathing offset around settled pinned picks (disabled when clicking/typing).
      if (b.pinned && !b.clicking) {
        desired.x += cos(subNow * 1.55 + b.phase) * 2.0;
        desired.y += sin(subNow * 2.05 + b.phase) * 1.8;
        desired = TClampInWindow(desired, win);
      }

      // Exponential target & arc smoothing eliminates sudden acceleration jerks on waypoint switch.
      double tRate = b.pinned ? 18.0 : (activeMotion ? 4.8 : 3.2);
      double tAlpha = 1.0 - exp(-tRate * h);
      b.smoothTarget = NSMakePoint(b.smoothTarget.x + (desired.x - b.smoothTarget.x) * tAlpha,
                                   b.smoothTarget.y + (desired.y - b.smoothTarget.y) * tAlpha);
      double cAlpha = 1.0 - exp(-3.0 * h);
      b.smoothCurve += (b.curveSign - b.smoothCurve) * cAlpha;

      CGFloat dx = b.smoothTarget.x - b.pos.x;
      CGFloat dy = b.smoothTarget.y - b.pos.y;
      CGFloat dist = hypot(dx, dy);

      // Critically-damped spring-damper: fast, silky convergence without harsh overshoot or jitter.
      double omega = b.pinned ? 9.5 : (activeMotion ? 4.3 : 2.9);
      double zeta = b.pinned ? 0.96 : 0.90;
      double k = omega * omega;
      double c = 2.0 * zeta * omega;
      CGFloat ax = dx * k - b.vel.x * c;
      CGFloat ay = dy * k - b.vel.y * c;

      // Smoothstep-tapered perpendicular curve steering for natural organic arcs.
      CGFloat arcT = MIN(1.0, MAX(0.0, (dist - 12.0) / 80.0));
      arcT = arcT * arcT * (3.0 - 2.0 * arcT);
      if (dist > 1.0 && arcT > 0.001) {
        CGFloat inv = 1.0 / dist;
        CGFloat arcMag = MIN(dist, 220.0) * (b.pinned ? 1.8 : 3.2) * b.smoothCurve * arcT;
        ax += (-dy * inv) * arcMag;
        ay += (dx * inv) * arcMag;
      }

      // Smooth quadratic inter-cursor repulsion while freely roaming.
      if (!b.pinned) {
        for (int j = 0; j < 3; j++) {
          if (j == i) continue;
          TCursorBody *o = bodies[kAgents[j]];
          CGFloat rx = b.pos.x - o.pos.x;
          CGFloat ry = b.pos.y - o.pos.y;
          CGFloat rd = hypot(rx, ry);
          if (rd > 1.0 && rd < 120.0) {
            CGFloat u = (120.0 - rd) / 120.0;
            CGFloat push = u * u * 1650.0 / rd;
            ax += rx * push;
            ay += ry * push;
          }
        }
        // Soft border cushion so roaming cursors bank gracefully away from editor edges.
        if (padR > padL && padB > padT) {
          if (b.pos.x < padL) ax += (padL - b.pos.x) * 18.0;
          if (b.pos.x > padR) ax -= (b.pos.x - padR) * 18.0;
          if (b.pos.y < padT) ay += (padT - b.pos.y) * 18.0;
          if (b.pos.y > padB) ay -= (b.pos.y - padB) * 18.0;
        }
      }

      b.vel = NSMakePoint(b.vel.x + ax * h, b.vel.y + ay * h);
      CGFloat speed = hypot(b.vel.x, b.vel.y);
      CGFloat maxSpeed = b.pinned ? 920.0 : (activeMotion ? 340.0 : 210.0);
      if (speed > maxSpeed) {
        CGFloat s = maxSpeed / speed;
        b.vel = NSMakePoint(b.vel.x * s, b.vel.y * s);
      }

      NSPoint next = NSMakePoint(b.pos.x + b.vel.x * h, b.pos.y + b.vel.y * h);
      NSPoint clamped = TClampInWindow(next, win);
      if (clamped.x != next.x) b.vel = NSMakePoint(-b.vel.x * 0.2, b.vel.y);
      if (clamped.y != next.y) b.vel = NSMakePoint(b.vel.x, -b.vel.y * 0.2);
      b.pos = clamped;

      CGFloat exactDist = hypot(b.target.x - b.pos.x, b.target.y - b.pos.y);
      if (b.pinned && b.onArrive && ((exactDist <= 2.2 && speed < 48.0) || exactDist <= 1.2 || (b.arriveDeadline > 0 && subNow >= b.arriveDeadline))) {
        b.pos = b.target;
        b.smoothTarget = b.target;
        b.vel = NSZeroPoint;
        void (^cb)(void) = b.onArrive;
        b.onArrive = nil;
        b.arriveDeadline = 0;
        cb();
      }
    }
  }
}

// Resolve a local workspace repo path from an editor window title (e.g. VS Code "lib.rs — cpp-to-rust-bench",
// JetBrains "cpp-to-rust-bench [~/Agent-dock/cpp-to-rust-bench]", Zed/Cursor/Grok IDE).
// Safety Rule 5: never auto-selects any Zeus repo.
static NSString *TResolveRepoFromWindowTitle(NSString *title) {
  if (!title.length) return nil;
  NSFileManager *fm = NSFileManager.defaultManager;
  NSString *home = NSHomeDirectory();
  NSString *cwdParent = [fm.currentDirectoryPath stringByDeletingLastPathComponent];
  NSMutableArray<NSString *> *roots = [@[
    [home stringByAppendingPathComponent:@"Agent-dock"],
    [home stringByAppendingPathComponent:@"Desktop"],
    [home stringByAppendingPathComponent:@"Documents"],
    [home stringByAppendingPathComponent:@"Projects"],
    home
  ] mutableCopy];
  if (cwdParent.length && ![roots containsObject:cwdParent]) [roots insertObject:cwdParent atIndex:0];
  // Extract bracketed path like "[~/Agent-dock/cpp-to-rust-bench]" (JetBrains) first.
  NSRange lb = [title rangeOfString:@"["];
  NSRange rb = [title rangeOfString:@"]"];
  if (lb.location != NSNotFound && rb.location != NSNotFound && rb.location > lb.location + 1) {
    NSString *inside = [[title substringWithRange:NSMakeRange(lb.location + 1, rb.location - lb.location - 1)] stringByExpandingTildeInPath];
    BOOL isDir = NO;
    if ([fm fileExistsAtPath:inside isDirectory:&isDir] && isDir && !TIsZeusRepo(inside)) return inside;
  }
  NSString *norm = [[title stringByReplacingOccurrencesOfString:@" — " withString:@" | "]
                           stringByReplacingOccurrencesOfString:@" – " withString:@" | "];
  norm = [norm stringByReplacingOccurrencesOfString:@" - " withString:@" | "];
  NSArray<NSString *> *parts = [norm componentsSeparatedByString:@" | "];
  for (NSInteger i = (NSInteger)parts.count - 1; i >= 0; i--) {
    NSString *seg = [parts[i] stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceAndNewlineCharacterSet];
    if (seg.length < 2 || [seg containsString:@"/"]) continue;
    NSString *low = seg.lowercaseString;
    if ([low isEqual:@"visual studio code"] || [low isEqual:@"code"] || [low isEqual:@"cursor"] ||
        [low isEqual:@"antigravity"] || [low isEqual:@"zed"] || [low isEqual:@"grok"] || [low isEqual:@"grok ide"]) continue;
    for (NSString *root in roots) {
      NSString *cand = [root stringByAppendingPathComponent:seg];
      BOOL isDir = NO;
      if ([fm fileExistsAtPath:cand isDirectory:&isDir] && isDir && !TIsZeusRepo(cand)) {
        if ([fm fileExistsAtPath:[cand stringByAppendingPathComponent:@".git"]] ||
            [fm fileExistsAtPath:[cand stringByAppendingPathComponent:@"Cargo.toml"]] ||
            [fm fileExistsAtPath:[cand stringByAppendingPathComponent:@"rust/Cargo.toml"]] ||
            [fm fileExistsAtPath:[cand stringByAppendingPathComponent:@"package.json"]] ||
            [fm fileExistsAtPath:[cand stringByAppendingPathComponent:@"Makefile"]]) {
          return cand;
        }
      }
    }
  }
  return nil;
}

// Thread-safe CoreGraphics window list snapshot (no AppKit calls on background threads).
static NSArray<NSDictionary *> *TCopyNormalWindowsCG(pid_t me, pid_t targetPid, NSRect *targetWinOut, NSString * __autoreleasing *targetTitleOut, BOOL *foundTargetOut) {
  if (foundTargetOut) *foundTargetOut = NO;
  if (targetTitleOut) *targetTitleOut = nil;
  NSMutableArray<NSDictionary *> *all = [NSMutableArray array];
  CFArrayRef list = CGWindowListCopyWindowInfo(kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID);
  if (!list) return all;
  for (NSDictionary *w in (__bridge NSArray *)list) {
    if ([w[(id)kCGWindowLayer] intValue] != 0) continue;
    pid_t pid = [w[(id)kCGWindowOwnerPID] intValue];
    if (pid == me) continue;
    CGRect b;
    if (!CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)w[(id)kCGWindowBounds], &b) || b.size.width < 200) continue;
    NSRect r = NSRectFromCGRect(b);
    [all addObject:@{@"b" : [NSValue valueWithRect:r], @"pid" : @(pid)}];
    if (targetPid > 0 && pid == targetPid && foundTargetOut && !(*foundTargetOut)) {
      if (targetWinOut) *targetWinOut = r;
      if (targetTitleOut && [w[(id)kCGWindowName] isKindOfClass:NSString.class]) *targetTitleOut = w[(id)kCGWindowName];
      *foundTargetOut = YES;
    }
  }
  CFRelease(list);
  return all;
}

static void TWriteScanDiag(NSString *repo, NSString *appName, pid_t pid, NSRect win, BOOL trusted,
                           NSArray *buttons, NSArray *texts, NSArray *textAreas, int budgetLeft, NSDictionary *choice) {
  static double sLastDiagAt = 0;
  double now = CACurrentMediaTime();
  if (sLastDiagAt > 0 && (now - sLastDiagAt) < 2.0 && !choice) return;
  sLastDiagAt = now;
  NSString *dir = [repo stringByAppendingPathComponent:@".halo"];
  [NSFileManager.defaultManager createDirectoryAtPath:dir withIntermediateDirectories:YES attributes:nil error:nil];
  [@"*\n" writeToFile:[dir stringByAppendingPathComponent:@".gitignore"] atomically:YES encoding:NSUTF8StringEncoding error:nil];
  NSMutableString *s = [NSMutableString string];
  [s appendFormat:@"time=%@ trusted=%d app=%@ pid=%d win=(%.0f,%.0f %.0fx%.0f) buttons=%lu texts=%lu textAreas=%lu budgetLeft=%d choice=%@\n",
                  [NSDate date], trusted, appName ?: @"", pid,
                  win.origin.x, win.origin.y, win.size.width, win.size.height,
                  (unsigned long)buttons.count, (unsigned long)texts.count, (unsigned long)textAreas.count,
                  budgetLeft, choice ? choice[@"question"] : @"(nil)"];
  if (choice) {
    for (TOption *o in choice[@"options"]) {
      [s appendFormat:@"  CHOICE[%d]: %@ @(%.0f,%.0f %.0fx%.0f)\n", o.digit, o.text, o.frame.origin.x, o.frame.origin.y, o.frame.size.width, o.frame.size.height];
    }
  } else if (buttons.count || texts.count) {
    NSArray *sortedB = [buttons sortedArrayUsingComparator:^NSComparisonResult(NSDictionary *a, NSDictionary *b) {
      return [@(((TOption *)b[@"o"]).frame.origin.y) compare:@(((TOption *)a[@"o"]).frame.origin.y)];
    }];
    [s appendString:@"-- bottom buttons (up to 30) --\n"];
    for (NSUInteger i = 0; i < sortedB.count && i < 30; i++) {
      TOption *o = sortedB[i][@"o"];
      NSString *t = [o.text stringByReplacingOccurrencesOfString:@"\n" withString:@"\\n"];
      if (t.length > 100) t = [[t substringToIndex:100] stringByAppendingString:@"…"];
      [s appendFormat:@"  [%@] @(%.0f,%.0f %.0fx%.0f) \"%@\"\n", sortedB[i][@"role"], o.frame.origin.x, o.frame.origin.y, o.frame.size.width, o.frame.size.height, t];
    }
    NSArray *sortedT = [texts sortedArrayUsingComparator:^NSComparisonResult(NSDictionary *a, NSDictionary *b) {
      return [@([b[@"f"] rectValue].origin.y) compare:@([a[@"f"] rectValue].origin.y)];
    }];
    [s appendString:@"-- bottom texts (up to 25) --\n"];
    for (NSUInteger i = 0; i < sortedT.count && i < 25; i++) {
      NSRect f = [sortedT[i][@"f"] rectValue];
      NSString *t = [sortedT[i][@"t"] stringByReplacingOccurrencesOfString:@"\n" withString:@"\\n"];
      if (t.length > 120) t = [[t substringToIndex:120] stringByAppendingString:@"…"];
      [s appendFormat:@"  [%@] @(%.0f,%.0f %.0fx%.0f) \"%@\"\n", sortedT[i][@"role"] ?: @"AXStaticText", f.origin.x, f.origin.y, f.size.width, f.size.height, t];
    }
  }
  [s writeToFile:[dir stringByAppendingPathComponent:@"scan-status.txt"] atomically:YES encoding:NSUTF8StringEncoding error:nil];
}

@class Trio;

// Live per-round streaming state shared with the Rust callback (mutated only on main queue).
@interface TRoundCtx : NSObject
@property(weak) Trio *trio;
@property(copy) NSString *fp;
@property NSUInteger token;
@property int round;
@property BOOL isSwarm;
@property BOOL writeToEditor;
@property(copy) NSString *swarmTask;
@property(copy) NSString *quarrelReason;
@property(copy) NSString *verifyBanner;
@property(copy) NSString *coordinator;
@property(strong) NSDictionary *choice;
@property(strong) NSMutableDictionary<NSString *, NSDictionary *> *liveVotes;   // agent -> {pick, why} or {proposal, confidence}
@property(strong) NSMutableDictionary<NSString *, NSString *> *liveStatus;      // agent -> short progress
@property(strong) NSMutableDictionary<NSString *, NSNumber *> *priorPicks;      // round 2: agent -> round 1 pick
@property(strong) NSMutableSet<NSString *> *liveErrors;
@end
@implementation TRoundCtx
@end

@interface Trio : NSObject <NSApplicationDelegate> {
  AXObserverRef _axObserver;
  AXUIElementRef _observedApp;
  pid_t _observedPid;
  CADisplayLink *_displayLink;
  NSTimer *_fallbackKinTimer;
  dispatch_queue_t _axQueue;
  dispatch_queue_t _winQueue;
  BOOL _axScanInFlight;
  BOOL _winRefreshInFlight;
}
@property(strong) NSStatusItem *item;
@property(strong) NSMutableDictionary<NSString *, NSPanel *> *panels;
@property(strong) NSMutableDictionary<NSString *, NSValue *> *panelSizes;
@property(strong) NSMutableDictionary<NSString *, NSValue *> *lastOrigins;
@property(strong) NSMutableDictionary<NSString *, TCursorBody *> *bodies;
@property(strong) NSMutableDictionary<NSString *, NSValue *> *tips;  // agent -> CG tip point
@property(strong) TBubble *bubble;
@property(strong) TDiffPanel *diffPanel;
@property(strong) NSDate *diffUntil;
@property BOOL liveDiffEnabled;
@property TState state;
@property NSUInteger voteToken;
@property(copy) NSString *current;           // fingerprint of the prompt being worked on
@property(strong) NSMutableSet *handled;     // fingerprints done (clicked, held, failed)
@property(strong) NSDictionary *choice;      // { question, options, context? }
@property NSRect win;                        // the frontmost code editor window (CG)
@property pid_t pid;
@property(copy) NSString *appName;
@property(copy) NSString *appBundleId;
@property(copy) NSString *autoRepo;
@property(copy) NSString *coordinator;       // antigravity (Gemini), claude, codex, auto
@property BOOL editorActive;                 // YES only while a code editor (or test window) is frontmost
@property BOOL paused;
@property BOOL swarmEnabled;
@property BOOL chatWriteEnabled;
@property BOOL editorWriteEnabled;
@property(strong) NSDictionary *lastChatComposer;
@property(strong) NSDictionary *lastCodeSurface;
@property(strong) NSDate *lastChatPostAt;
@property(strong) NSMutableSet *postedChatMsgs;
@property(strong) NSDictionary *authStatus;  // { claude, codex, gemini } -> ready|signin|missing
@property(strong) NSDictionary *freefallInfo;
@property(strong) NSDictionary *lastSwarmInfo;
@property(strong) TRoundCtx *activeRound;
@property(strong) NSDate *roundStartedAt;
@property(strong) NSDate *lastSwarmPoll;
@property BOOL swarmPollInFlight;
@property double lastKinematicsAt;
@property(strong) NSArray *lastAllWindows;
@property(strong) NSDate *lastWindowsAt;
@property(strong) NSWindow *testWindow;
@property(strong) NSDate *bubbleUntil;
// AXObserver + scan cache
@property BOOL axDirty;
@property BOOL scanScheduled;
@property(strong) NSDictionary *cachedScan;
@property NSRect cachedWin;
@property pid_t cachedPid;
@property(strong) NSDate *cachedAt;
@property pid_t lastTargetPid;
@property(copy) NSString *lastTargetName;
- (void)noteAXChanged;
- (void)handleStreamEvent:(NSDictionary *)ev roundCtx:(TRoundCtx *)rctx;
@end

static void TAxChanged(AXObserverRef observer, AXUIElementRef element, CFStringRef notification, void *refcon) {
  Trio *t = (__bridge Trio *)refcon;
  [t noteAXChanged];
}

static void TTrioStreamCB(const char *event_json, void *ctx) {
  if (!event_json || !ctx) return;
  NSData *data = [NSData dataWithBytes:event_json length:strlen(event_json)];
  NSDictionary *ev = [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
  if (![ev isKindOfClass:NSDictionary.class]) return;
  TRoundCtx *rctx = (__bridge TRoundCtx *)ctx;
  dispatch_async(dispatch_get_main_queue(), ^{
    [rctx.trio handleStreamEvent:ev roundCtx:rctx];
  });
}

static int TDumpAX(NSString *target, NSString *outPath);

@implementation Trio

- (void)dealloc {
  [self stopDisplayLink];
  [self detachObserver];
  [NSNotificationCenter.defaultCenter removeObserver:self];
  [NSWorkspace.sharedWorkspace.notificationCenter removeObserver:self];
}

- (NSString *)repo {
  if (self.autoRepo.length && [NSFileManager.defaultManager fileExistsAtPath:self.autoRepo] && !TIsZeusRepo(self.autoRepo)) {
    return self.autoRepo;
  }
  NSString *r = [NSUserDefaults.standardUserDefaults stringForKey:@"repo"];
  return r.length ? r : [NSHomeDirectory() stringByAppendingPathComponent:@"Agent-dock/halo"];
}

- (NSString *)coordinatorName {
  NSString *c = self.coordinator.lowercaseString ?: @"antigravity";
  if ([c isEqual:@"claude"]) return @"Claude";
  if ([c isEqual:@"codex"]) return @"Codex";
  if ([c isEqual:@"auto"]) return @"Auto";
  return @"Antigravity (Gemini)";
}

- (void)stopDisplayLink {
  if (_displayLink) {
    [_displayLink invalidate];
    _displayLink = nil;
  }
  if (_fallbackKinTimer) {
    [_fallbackKinTimer invalidate];
    _fallbackKinTimer = nil;
  }
}

- (void)startDisplayLink {
  [self stopDisplayLink];
  NSScreen *scr = NSScreen.mainScreen ?: NSScreen.screens.firstObject;
  if (scr && [scr respondsToSelector:@selector(displayLinkWithTarget:selector:)]) {
    CADisplayLink *dl = [scr displayLinkWithTarget:self selector:@selector(kinematicsDisplayLink:)];
    dl.preferredFrameRateRange = CAFrameRateRangeMake(60, 120, 120);
    [dl addToRunLoop:NSRunLoop.mainRunLoop forMode:NSRunLoopCommonModes];
    _displayLink = dl;
  } else {
    _fallbackKinTimer = [NSTimer timerWithTimeInterval:1.0 / 60.0 target:self selector:@selector(kinematicsTimerTick) userInfo:nil repeats:YES];
    [NSRunLoop.mainRunLoop addTimer:_fallbackKinTimer forMode:NSRunLoopCommonModes];
  }
}

- (void)screenParametersChanged:(NSNotification *)n {
  [self startDisplayLink];
}

- (void)applicationDidFinishLaunching:(NSNotification *)n {
  _axQueue = dispatch_queue_create("com.rathnams.halo.ax", DISPATCH_QUEUE_SERIAL);
  _winQueue = dispatch_queue_create("com.rathnams.halo.win", DISPATCH_QUEUE_SERIAL);
  self.panels = [NSMutableDictionary dictionary];
  self.panelSizes = [NSMutableDictionary dictionary];
  self.lastOrigins = [NSMutableDictionary dictionary];
  self.bodies = [NSMutableDictionary dictionary];
  for (int i = 0; i < 3; i++) self.bodies[kAgents[i]] = [TCursorBody new];
  self.tips = [NSMutableDictionary dictionary];
  self.handled = [NSMutableSet set];
  self.bubble = [TBubble new];
  self.diffPanel = [TDiffPanel new];
  self.liveDiffEnabled = [NSUserDefaults.standardUserDefaults objectForKey:@"liveDiffEnabled"]
      ? [NSUserDefaults.standardUserDefaults boolForKey:@"liveDiffEnabled"] : YES;
  self.axDirty = YES;
  // Default background auto-swarm to OFF so cursors stay calm during normal editing
  // (explicit Go / .halo/go.json / handoff @mentions still fire immediately).
  self.swarmEnabled = [NSUserDefaults.standardUserDefaults objectForKey:@"autoSwarmV2"]
      ? [NSUserDefaults.standardUserDefaults boolForKey:@"autoSwarmV2"] : NO;
  self.chatWriteEnabled = [NSUserDefaults.standardUserDefaults objectForKey:@"chatWriteEnabled"]
      ? [NSUserDefaults.standardUserDefaults boolForKey:@"chatWriteEnabled"] : NO;
  self.editorWriteEnabled = [NSUserDefaults.standardUserDefaults objectForKey:@"editorWriteEnabled"]
      ? [NSUserDefaults.standardUserDefaults boolForKey:@"editorWriteEnabled"] : YES;
  self.coordinator = [NSUserDefaults.standardUserDefaults stringForKey:@"coordinator"] ?: @"antigravity";
  self.postedChatMsgs = [NSMutableSet set];
  self.lastKinematicsAt = CACurrentMediaTime();

  NSDictionary *opts = @{(__bridge id)kAXTrustedCheckOptionPrompt : @YES};
  AXIsProcessTrustedWithOptions((__bridge CFDictionaryRef)opts);

  self.item = [NSStatusBar.systemStatusBar statusItemWithLength:NSVariableStatusItemLength];
  self.item.button.title = @"◢◤◢";
  self.item.button.toolTip = @"Halo: three agent cursors (VS Code, Antigravity, JetBrains, Zed, Cursor, Grok IDE)";
  [self rebuildMenu];
  [self refreshAuthStatus];

  // Fast async scan/swarm coordinator (0.75s) + 1Hz live cursor heartbeat + 120Hz ProMotion display link.
  NSTimer *scanTimer = [NSTimer timerWithTimeInterval:0.75 target:self selector:@selector(tick) userInfo:nil repeats:YES];
  [NSRunLoop.mainRunLoop addTimer:scanTimer forMode:NSRunLoopCommonModes];
  NSTimer *hbTimer = [NSTimer timerWithTimeInterval:1.0 target:self selector:@selector(statusHeartbeatTick) userInfo:nil repeats:YES];
  [NSRunLoop.mainRunLoop addTimer:hbTimer forMode:NSRunLoopCommonModes];
  [NSNotificationCenter.defaultCenter addObserver:self selector:@selector(screenParametersChanged:)
                                             name:NSApplicationDidChangeScreenParametersNotification object:nil];
  // Instantaneously hide cursors and overlays the millisecond the user switches away from a code IDE
  // (e.g. to Antigravity App chat, Chrome, Terminal, Finder, or another Mission Control Space).
  NSNotificationCenter *wnc = NSWorkspace.sharedWorkspace.notificationCenter;
  [wnc addObserver:self selector:@selector(workspaceContextChanged:) name:NSWorkspaceDidActivateApplicationNotification object:nil];
  [wnc addObserver:self selector:@selector(workspaceContextChanged:) name:NSWorkspaceDidDeactivateApplicationNotification object:nil];
  [wnc addObserver:self selector:@selector(workspaceContextChanged:) name:NSWorkspaceDidHideApplicationNotification object:nil];
  [wnc addObserver:self selector:@selector(workspaceContextChanged:) name:NSWorkspaceActiveSpaceDidChangeNotification object:nil];
  [self startDisplayLink];

  if ([NSProcessInfo.processInfo.arguments containsObject:@"--test"])
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{ [self showTest]; });
}

- (void)applicationWillTerminate:(NSNotification *)n {
  [self stopDisplayLink];
  [self detachObserver];
  [NSWorkspace.sharedWorkspace.notificationCenter removeObserver:self];
}

- (void)workspaceContextChanged:(NSNotification *)n {
  NSRunningApplication *front = NSWorkspace.sharedWorkspace.frontmostApplication;
  BOOL isSelfTest = (front.processIdentifier == getpid() && self.testWindow.isVisible && self.testWindow.isKeyWindow);
  if (!isSelfTest && !ACIsEditorApp(front)) {
    [self detachObserver];
    [self hideAllOverlays];
    return;
  }
  if (!self.paused) {
    self.axDirty = YES;
    [self tick];
  }
}

- (void)refreshAuthStatus {
  dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
    char *r = fx_agent_auth_status();
    NSDictionary *st = r ? [NSJSONSerialization JSONObjectWithData:[NSData dataWithBytes:r length:strlen(r)] options:0 error:nil] : nil;
    fx_free(r);
    char *fr = fx_freefall_status();
    NSDictionary *ff = fr ? [NSJSONSerialization JSONObjectWithData:[NSData dataWithBytes:fr length:strlen(fr)] options:0 error:nil] : nil;
    fx_free(fr);
    dispatch_async(dispatch_get_main_queue(), ^{
      if ([st isKindOfClass:NSDictionary.class]) self.authStatus = st;
      if ([ff isKindOfClass:NSDictionary.class]) self.freefallInfo = ff;
      [self rebuildMenu];
    });
  });
}

- (void)signInClaudeOAuth {
  char *cmdC = fx_login_command("claude");
  NSString *cmd = cmdC ? [NSString stringWithUTF8String:cmdC] : @"env -u ANTHROPIC_API_KEY -u ANTHROPIC_AUTH_TOKEN -u ANTHROPIC_BASE_URL claude auth login";
  fx_free(cmdC);
  NSString *esc = [cmd stringByReplacingOccurrencesOfString:@"\"" withString:@"\\\""];
  NSString *script = [NSString stringWithFormat:@"tell application \"Terminal\"\nactivate\ndo script \"%@\"\nend tell", esc];
  NSTask *t = [NSTask new];
  t.executableURL = [NSURL fileURLWithPath:@"/usr/bin/osascript"];
  t.arguments = @[ @"-e", script ];
  [t launchAndReturnError:nil];
}

- (void)rebuildMenu {
  NSMenu *m = [NSMenu new];
  BOOL axOk = AXIsProcessTrusted();
  NSString *repoTitle = self.autoRepo.length
      ? [NSString stringWithFormat:@"Repo: %@ (auto from %@)", self.repo.lastPathComponent, self.appName ?: @"editor"]
      : [NSString stringWithFormat:@"Repo: %@", self.repo.lastPathComponent];
  [m addItemWithTitle:repoTitle action:nil keyEquivalent:@""];
  [m addItemWithTitle:[NSString stringWithFormat:@"Coordinator: %@ (click to switch)", [self coordinatorName]] action:@selector(cycleCoordinator) keyEquivalent:@""].target = self;
  if (axOk) {
    [m addItemWithTitle:@"Accessibility: Enabled" action:nil keyEquivalent:@""];
  } else {
    [m addItemWithTitle:@"Accessibility: Enable in System Settings…" action:@selector(openAXSettings) keyEquivalent:@""].target = self;
  }
  NSString *clSt = self.authStatus[@"claude"] ?: @"checking…";
  NSString *cxSt = self.authStatus[@"codex"] ?: @"…";
  NSString *gmSt = self.authStatus[@"gemini"] ?: @"…";
  if ([clSt isEqual:@"ready"]) {
    [m addItemWithTitle:[NSString stringWithFormat:@"OAuth: Claude ready · Codex %@ · Gemini %@", cxSt, gmSt] action:@selector(refreshAuthStatus) keyEquivalent:@""].target = self;
  } else {
    [m addItemWithTitle:[NSString stringWithFormat:@"Sign in Claude (OAuth, no API key)… [%@]", clSt] action:@selector(signInClaudeOAuth) keyEquivalent:@""].target = self;
  }
  if ([self.freefallInfo[@"available"] boolValue]) {
    [m addItemWithTitle:@"Action backend: AX + Freefall ready" action:nil keyEquivalent:@""];
  }
  [m addItem:NSMenuItem.separatorItem];
  [m addItemWithTitle:@"Go! Start Ensemble in Editor" action:@selector(triggerEnsembleGoNow) keyEquivalent:@""].target = self;
  [m addItemWithTitle:self.swarmEnabled ? @"Auto-swarm on passive edits: On" : @"Auto-swarm on passive edits: Off (Go / @mentions)" action:@selector(toggleSwarm) keyEquivalent:@""].target = self;
  [m addItemWithTitle:self.editorWriteEnabled ? @"Apply Top-K patches & IDE diff: On" : @"Apply Top-K patches & IDE diff: Off" action:@selector(toggleEditorWrite) keyEquivalent:@""].target = self;
  [m addItemWithTitle:self.liveDiffEnabled ? @"Open native IDE diff tab: On" : @"Open native IDE diff tab: Off" action:@selector(toggleLiveDiff) keyEquivalent:@""].target = self;
  [m addItemWithTitle:self.chatWriteEnabled ? @"Auto-type summary to chat: On" : @"Auto-type summary to chat: Off" action:@selector(toggleChatWrite) keyEquivalent:@""].target = self;
  [m addItemWithTitle:@"Direct-type code into editor now" action:@selector(triggerEditorWriteNow) keyEquivalent:@""].target = self;
  [m addItemWithTitle:@"Have cursors message chat now" action:@selector(triggerSwarmNow) keyEquivalent:@""].target = self;
  [m addItem:NSMenuItem.separatorItem];
  NSString *benchRepo = [NSHomeDirectory() stringByAppendingPathComponent:@"Agent-dock/cpp-to-rust-bench"];
  if ([NSFileManager.defaultManager fileExistsAtPath:benchRepo] && ![self.repo isEqual:benchRepo]) {
    [m addItemWithTitle:@"Switch repo → cpp-to-rust-bench" action:@selector(useBenchRepo) keyEquivalent:@""].target = self;
  }
  [m addItemWithTitle:@"Choose repo…" action:@selector(chooseRepo) keyEquivalent:@""].target = self;
  [m addItemWithTitle:@"Open handoff.md" action:@selector(openHandoff) keyEquivalent:@""].target = self;
  [m addItemWithTitle:@"Open shared context memory" action:@selector(openContextMemory) keyEquivalent:@""].target = self;
  [m addItemWithTitle:@"Dump front AX tree" action:@selector(dumpFrontAX) keyEquivalent:@""].target = self;
  [m addItem:NSMenuItem.separatorItem];
  [m addItemWithTitle:self.paused ? @"Resume cursors" : @"Pause cursors" action:@selector(togglePause) keyEquivalent:@""].target = self;
  [m addItemWithTitle:@"Show a test prompt" action:@selector(showTest) keyEquivalent:@""].target = self;
  [m addItem:NSMenuItem.separatorItem];
  [m addItemWithTitle:@"Quit Halo" action:@selector(terminate:) keyEquivalent:@"q"];
  self.item.menu = m;
}

- (void)cycleCoordinator {
  NSArray *order = @[ @"antigravity", @"claude", @"codex", @"auto" ];
  NSUInteger idx = [order indexOfObject:self.coordinator ?: @"antigravity"];
  self.coordinator = order[(idx == NSNotFound ? 0 : idx + 1) % order.count];
  [NSUserDefaults.standardUserDefaults setObject:self.coordinator forKey:@"coordinator"];
  [self rebuildMenu];
}

- (void)toggleSwarm {
  self.swarmEnabled = !self.swarmEnabled;
  [NSUserDefaults.standardUserDefaults setBool:self.swarmEnabled forKey:@"autoSwarmV2"];
  [self rebuildMenu];
}

- (void)toggleEditorWrite {
  self.editorWriteEnabled = !self.editorWriteEnabled;
  [NSUserDefaults.standardUserDefaults setBool:self.editorWriteEnabled forKey:@"editorWriteEnabled"];
  [self rebuildMenu];
}

- (void)toggleLiveDiff {
  self.liveDiffEnabled = !self.liveDiffEnabled;
  [NSUserDefaults.standardUserDefaults setBool:self.liveDiffEnabled forKey:@"liveDiffEnabled"];
  if (!self.liveDiffEnabled) [self.diffPanel orderOut:nil];
  [self rebuildMenu];
}

- (void)toggleChatWrite {
  self.chatWriteEnabled = !self.chatWriteEnabled;
  [NSUserDefaults.standardUserDefaults setBool:self.chatWriteEnabled forKey:@"chatWriteEnabled"];
  [self rebuildMenu];
}

- (void)useBenchRepo {
  NSString *benchRepo = [NSHomeDirectory() stringByAppendingPathComponent:@"Agent-dock/cpp-to-rust-bench"];
  self.autoRepo = nil;
  [NSUserDefaults.standardUserDefaults setObject:benchRepo forKey:@"repo"];
  [self rebuildMenu];
}

- (void)openContextMemory {
  NSString *p = [self.repo stringByAppendingPathComponent:@".halo/context.json"];
  if (![NSFileManager.defaultManager fileExistsAtPath:p]) fx_trio_record(self.repo.UTF8String, "Shared context memory opened.");
  [NSWorkspace.sharedWorkspace openURL:[NSURL fileURLWithPath:p]];
}

- (void)triggerEnsembleGoNow {
  if (self.state != TIdle && self.state != THeld) return;
  NSString *r = self.repo;
  BOOL isCppRust = [NSFileManager.defaultManager fileExistsAtPath:[r stringByAppendingPathComponent:@"cpp"]] &&
                   [NSFileManager.defaultManager fileExistsAtPath:[r stringByAppendingPathComponent:@"rust/Cargo.toml"]];
  NSString *task = isCppRust
      ? @"Optimize encode_varint in rust/crates/aether-core/src/lib.rs with Vec::with_capacity(10) and add a unit test verifying zero extra reallocations and exact parity"
      : @"Make one concrete, verified improvement to the active file in this workspace";
  // Prefer clean verified file patches + native IDE diff tabs over keystroke typing.
  [self startSwarmWithTask:task file:(isCppRust ? @"rust/crates/aether-core/src/lib.rs" : @"") fp:@"" writeToEditor:NO coordinator:self.coordinator allowSingleVerified:NO];
}

- (void)triggerSwarmNow {
  if (self.state != TIdle && self.state != THeld) return;
  [self startSwarmWithTask:@"Review the active repo and give the main agent in chat one concise Top-K recommendation" file:@"" fp:@"" writeToEditor:NO coordinator:self.coordinator allowSingleVerified:NO];
}

- (void)triggerEditorWriteNow {
  if (self.state != TIdle && self.state != THeld) return;
  [self startSwarmWithTask:@"Review the active repo and produce one concise, verified code improvement to actively write in the editor" file:@"" fp:@"" writeToEditor:YES coordinator:self.coordinator allowSingleVerified:YES];
}

- (void)openAXSettings {
  [NSWorkspace.sharedWorkspace openURL:[NSURL URLWithString:@"x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"]];
}

- (void)dumpFrontAX {
  NSString *dir = [self.repo stringByAppendingPathComponent:@".halo"];
  [NSFileManager.defaultManager createDirectoryAtPath:dir withIntermediateDirectories:YES attributes:nil error:nil];
  NSString *outPath = [dir stringByAppendingPathComponent:@"ax-dump.txt"];
  NSString *target = self.lastTargetPid > 0 ? [NSString stringWithFormat:@"%d", self.lastTargetPid] : @"Antigravity";
  dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
    TDumpAX(target, outPath);
  });
}

- (void)chooseRepo {
  NSOpenPanel *p = [NSOpenPanel openPanel];
  p.canChooseDirectories = YES;
  p.canChooseFiles = NO;
  p.directoryURL = [NSURL fileURLWithPath:self.repo];
  [NSApp activateIgnoringOtherApps:YES];
  if ([p runModal] == NSModalResponseOK) {
    self.autoRepo = nil;
    [NSUserDefaults.standardUserDefaults setObject:p.URL.path forKey:@"repo"];
    [self rebuildMenu];
  }
}

- (void)openHandoff {
  NSString *p = [self.repo stringByAppendingPathComponent:@".halo/handoff.md"];
  if (![NSFileManager.defaultManager fileExistsAtPath:p]) fx_trio_record(self.repo.UTF8String, "Notebook opened.");
  [NSWorkspace.sharedWorkspace openURL:[NSURL fileURLWithPath:p]];
}

- (void)togglePause {
  self.paused = !self.paused;
  if (self.paused) {
    [self detachObserver];
    for (NSPanel *p in self.panels.allValues) [p orderOut:nil];
    [self.bubble orderOut:nil];
    [self.diffPanel orderOut:nil];
  } else {
    self.axDirty = YES;
  }
  [self rebuildMenu];
}

// A window of our own with a made-up choice prompt, to see the cursors work without an editor.
- (void)showTest {
  if (!self.testWindow) {
    NSWindow *w = [[NSWindow alloc] initWithContentRect:NSMakeRect(0, 0, 520, 300) styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskClosable backing:NSBackingStoreBuffered defer:NO];
    w.title = @"Halo test prompt";
    w.releasedWhenClosed = NO;
    NSTextField *q = [NSTextField labelWithString:@"Which state library should the settings screen use?"];
    q.frame = NSMakeRect(24, 240, 470, 22);
    [w.contentView addSubview:q];
    NSArray *opts = @[ @"1. Keep plain React useState in the screen", @"2. Add Zustand for a small shared store", @"3. Move it all into Redux Toolkit" ];
    for (NSUInteger i = 0; i < opts.count; i++) {
      NSButton *b = [NSButton buttonWithTitle:opts[i] target:self action:@selector(testPicked:)];
      b.frame = NSMakeRect(24, 190 - i * 44, 470, 32);
      b.alignment = NSTextAlignmentLeft;
      b.tag = i + 1;
      [w.contentView addSubview:b];
    }
    [w center];
    self.testWindow = w;
  }
  [self.handled removeAllObjects];
  self.axDirty = YES;
  [NSApp activateIgnoringOtherApps:YES];
  [self.testWindow makeKeyAndOrderFront:nil];
}

- (void)testPicked:(NSButton *)b {
  self.testWindow.title = [NSString stringWithFormat:@"Halo test prompt: option %ld clicked", (long)b.tag];
}

#pragma mark AXObserver caching

- (void)detachObserver {
  if (_axObserver) {
    CFRunLoopRemoveSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(_axObserver), kCFRunLoopDefaultMode);
    CFRelease(_axObserver);
    _axObserver = NULL;
  }
  if (_observedApp) {
    CFRelease(_observedApp);
    _observedApp = NULL;
  }
  _observedPid = 0;
  self.cachedScan = nil;
  self.cachedAt = nil;
  self.axDirty = YES;
}

- (void)attachObserverForPid:(pid_t)pid {
  if (pid == _observedPid && _axObserver) return;
  [self detachObserver];
  if (pid <= 0 || !AXIsProcessTrusted()) return;
  AXUIElementRef app = AXUIElementCreateApplication(pid);
  // Electron editors (VS Code, Cursor, Antigravity, Grok IDE) only expose their DOM tree once asked.
  AXUIElementSetAttributeValue(app, CFSTR("AXManualAccessibility"), kCFBooleanTrue);
  AXUIElementSetAttributeValue(app, CFSTR("AXEnhancedUserInterface"), kCFBooleanTrue);
  AXUIElementSetMessagingTimeout(app, 0.45);

  AXObserverRef obs = NULL;
  if (AXObserverCreate(pid, TAxChanged, &obs) == kAXErrorSuccess && obs) {
    CFStringRef notifs[] = {
      kAXCreatedNotification,
      kAXUIElementDestroyedNotification,
      kAXValueChangedNotification,
      kAXLayoutChangedNotification,
      kAXFocusedUIElementChangedNotification,
      kAXFocusedWindowChangedNotification,
      kAXTitleChangedNotification,
      kAXSelectedChildrenChangedNotification
    };
    for (size_t i = 0; i < sizeof(notifs) / sizeof(notifs[0]); i++) {
      AXObserverAddNotification(obs, app, notifs[i], (__bridge void *)self);
    }
    CFRunLoopAddSource(CFRunLoopGetMain(), AXObserverGetRunLoopSource(obs), kCFRunLoopDefaultMode);
    _axObserver = obs;
  }
  _observedApp = app;
  _observedPid = pid;
  self.axDirty = YES;
}

- (void)noteAXChanged {
  self.axDirty = YES;
  if (self.paused || self.scanScheduled) return;
  if (self.state != TIdle && self.state != THeld) return;
  self.scanScheduled = YES;
  dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(0.12 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
    self.scanScheduled = NO;
    if (self.axDirty && !self.paused && (self.state == TIdle || self.state == THeld)) [self tick];
  });
}

#pragma mark Pointers & 120Hz ProMotion Kinematics

- (NSPanel *)panelFor:(NSString *)agent {
  NSPanel *p = self.panels[agent];
  if (p) return p;
  p = [[NSPanel alloc] initWithContentRect:NSMakeRect(0, 0, 40, 40) styleMask:NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel backing:NSBackingStoreBuffered defer:YES];
  p.opaque = NO;
  p.backgroundColor = NSColor.clearColor;
  p.hasShadow = NO;
  p.ignoresMouseEvents = YES;
  p.level = NSStatusWindowLevel;
  p.hidesOnDeactivate = NO;
  p.releasedWhenClosed = NO;
  p.collectionBehavior = NSWindowCollectionBehaviorMoveToActiveSpace | NSWindowCollectionBehaviorFullScreenAuxiliary | NSWindowCollectionBehaviorIgnoresCycle;
  ACCursorView *cv = [[ACCursorView alloc] initWithFrame:NSMakeRect(0, 0, 40, 40)];
  cv.wantsLayer = YES;
  cv.layerContentsRedrawPolicy = NSViewLayerContentsRedrawOnSetNeedsDisplay;
  p.contentView = cv;
  self.panels[agent] = p;
  return p;
}

- (void)setCursorStyle:(NSString *)agent status:(NSString *)status badge:(NSString *)badge winner:(BOOL)winner live:(BOOL)live {
  NSMutableDictionary *info = [@{
    @"agent" : agent, @"name" : AgentName(agent), @"colors" : AgentColors(agent), @"verb" : status ?: @"watching", @"file" : @"",
    @"live" : @(live), @"dark" : @([agent isEqual:@"codex"]), @"winner" : @(winner)
  } mutableCopy];
  if (badge.length) info[@"badge"] = badge;
  NSPanel *p = [self panelFor:agent];
  ACCursorView *v = (ACCursorView *)p.contentView;
  if (![v.info isEqual:info]) {
    v.info = info;
    self.panelSizes[agent] = [NSValue valueWithSize:[ACCursorView sizeFor:info]];
    v.needsDisplay = YES;
  } else if (!self.panelSizes[agent]) {
    self.panelSizes[agent] = [NSValue valueWithSize:[ACCursorView sizeFor:info]];
  }
}

// Pin an agent's kinematic cursor to smoothly glide onto `tip` (CG coords) inside the editor window.
- (void)move:(NSString *)agent to:(NSPoint)tip status:(NSString *)status badge:(NSString *)badge winner:(BOOL)winner live:(BOOL)live then:(void (^)(void))done {
  [self setCursorStyle:agent status:status badge:badge winner:winner live:live];
  TCursorBody *b = self.bodies[agent];
  if (!b) { b = [TCursorBody new]; self.bodies[agent] = b; }
  NSPoint clamped = TClampInWindow(tip, self.win);
  b.pinned = YES;
  b.clicking = (done != nil);
  b.target = clamped;
  b.curveSign = (arc4random_uniform(2) == 0) ? 1.0 : -1.0;
  b.onArrive = done;
  b.arriveDeadline = done ? (CACurrentMediaTime() + 0.85) : 0;
  self.tips[agent] = [NSValue valueWithPoint:clamped];
  if (!b.initialized && self.win.size.width >= 60) {
    b.pos = TRandomSpotInWindow(self.win, @[]);
    b.smoothTarget = b.pos;
    b.smoothCurve = b.curveSign;
    b.initialized = YES;
  }
  if (done && hypot(b.target.x - b.pos.x, b.target.y - b.pos.y) <= 2.2) {
    b.pos = b.target;
    b.smoothTarget = b.target;
    b.vel = NSZeroPoint;
    b.onArrive = nil;
    b.arriveDeadline = 0;
    done();
  }
}

- (void)move:(NSString *)agent to:(NSPoint)tip status:(NSString *)status live:(BOOL)live then:(void (^)(void))done {
  [self move:agent to:tip status:status badge:nil winner:NO live:live then:done];
}

// Release all three cursors into independent free-roam kinematics inside the frontmost code editor.
- (void)roamFreeWithStatus:(NSString *)status live:(BOOL)live {
  for (int i = 0; i < 3; i++) {
    NSString *a = kAgents[i];
    TCursorBody *b = self.bodies[a];
    b.pinned = NO;
    b.clicking = NO;
    b.onArrive = nil;
    [self setCursorStyle:a status:status badge:nil winner:NO live:live];
  }
}

// Update idle cursors with live per-agent session/claim/memory telemetry from `lastSwarmInfo`.
- (void)applyIdleCursorUpdates {
  if (self.state != TIdle) return;
  NSDictionary *liveMap = [self.lastSwarmInfo[@"agent_live"] isKindOfClass:NSDictionary.class] ? self.lastSwarmInfo[@"agent_live"] : nil;
  for (int i = 0; i < 3; i++) {
    NSString *a = kAgents[i];
    TCursorBody *b = self.bodies[a];
    b.pinned = NO;
    b.clicking = NO;
    b.onArrive = nil;
    NSDictionary *entry = [liveMap[a] isKindOfClass:NSDictionary.class] ? liveMap[a] : nil;
    NSString *st = ([entry[@"status"] isKindOfClass:NSString.class] && [entry[@"status"] length]) ? entry[@"status"] : @"watching";
    BOOL isLive = [entry[@"live"] boolValue];
    [self setCursorStyle:a status:st badge:nil winner:NO live:isLive];
  }
}

- (NSString *)formatTimedStatus:(NSString *)raw fallback:(NSString *)fallback secs:(int)secs {
  NSString *base = raw.length ? raw : fallback;
  if (secs < 1) return base;
  while ([base hasSuffix:@"…"] || [base hasSuffix:@"."]) base = [base substringToIndex:base.length - 1];
  base = [base stringByTrimmingCharactersInSet:NSCharacterSet.whitespaceCharacterSet];
  if (!base.length) base = @"working";
  return [NSString stringWithFormat:@"%@ · %ds", base, secs];
}

// 1 Hz live elapsed heartbeat so active voting/swarming cursors and bubble never look frozen.
- (void)statusHeartbeatTick {
  if (self.paused || !self.editorActive) return;
  if ((self.state == TVoting || self.state == TArguing || self.state == TSwarming) && self.activeRound && self.roundStartedAt) {
    TRoundCtx *rctx = self.activeRound;
    if (rctx.token != self.voteToken) return;
    int secs = MAX(1, (int)floor(-self.roundStartedAt.timeIntervalSinceNow));
    BOOL anyPending = NO;
    for (int i = 0; i < 3; i++) {
      NSString *a = kAgents[i];
      if (rctx.liveVotes[a] || [rctx.liveErrors containsObject:a]) continue;
      anyPending = YES;
      NSString *fb = rctx.isSwarm ? @"swarming" : (rctx.round == 2 ? @"arguing" : @"thinking");
      NSString *pill = [self formatTimedStatus:rctx.liveStatus[a] fallback:fb secs:secs];
      [self setCursorStyle:a status:pill badge:nil winner:NO live:YES];
    }
    if (anyPending) {
      if (rctx.isSwarm) [self renderSwarmBubble:rctx];
      else [self renderLiveBubble:rctx];
    }
  }
}

- (void)hidePointers {
  self.editorActive = NO;
  for (NSPanel *p in self.panels.allValues) [p orderOut:nil];
  [self.diffPanel orderOut:nil];
}

- (void)hideAllOverlays {
  [self hidePointers];
  [self.bubble orderOut:nil];
}

// Strict live gate: YES only while an actual code IDE (or Halo's explicit --test window) is frontmost
// with a valid visible on-screen window rect. Prevents cursors/bubbles from ever leaking outside IDEs.
- (BOOL)isFrontEditorLive {
  if (self.paused || !self.editorActive || self.win.size.width < 60 || self.win.size.height < 60) return NO;
  NSRunningApplication *front = NSWorkspace.sharedWorkspace.frontmostApplication;
  if (!front || front.processIdentifier != self.pid) return NO;
  if (self.pid == getpid()) return self.testWindow.isVisible && self.testWindow.isKeyWindow;
  return ACIsEditorApp(front);
}

// Non-blocking CoreGraphics window-stack refresh on `_winQueue` (zero main-thread stalls).
// Also auto-detects the active workspace repo from VS Code / Antigravity / JetBrains / Zed / Cursor / Grok IDE titles.
- (void)refreshWindowsAsyncForPid:(pid_t)targetPid completion:(void (^)(BOOL found, NSRect winRect))done {
  if (_winRefreshInFlight && !done) return;
  _winRefreshInFlight = YES;
  pid_t me = getpid();
  dispatch_async(_winQueue, ^{
    NSRect targetWin = NSZeroRect;
    NSString *targetTitle = nil;
    BOOL found = NO;
    NSArray<NSDictionary *> *all = TCopyNormalWindowsCG(me, targetPid, &targetWin, &targetTitle, &found);
    NSString *detectedRepo = (found && targetPid != me) ? TResolveRepoFromWindowTitle(targetTitle) : nil;
    dispatch_async(dispatch_get_main_queue(), ^{
      self->_winRefreshInFlight = NO;
      self.lastAllWindows = all;
      self.lastWindowsAt = [NSDate date];
      if (targetPid == self.pid && targetPid != me) {
        if (found && targetWin.size.width >= 60 && targetWin.size.height >= 60) {
          self.win = targetWin;
        } else {
          // The IDE window was minimized, closed, or moved off-Space: hide immediately.
          [self hideAllOverlays];
        }
      }
      if (detectedRepo.length && ![self.autoRepo isEqual:detectedRepo]) {
        self.autoRepo = detectedRepo;
        [self rebuildMenu];
      }
      if (done) done(found, targetWin);
    });
  });
}

- (void)kinematicsDisplayLink:(CADisplayLink *)link {
  double now = CACurrentMediaTime();
  [self kinematicsStepAt:now];
}

- (void)kinematicsTimerTick {
  [self kinematicsStepAt:CACurrentMediaTime()];
}

// 120Hz ProMotion vsync-locked kinematics loop: zero main-thread IPC, zero per-frame redraws
// (pure WindowServer `setFrameOrigin:` GPU moves), Retina sub-pixel snapping, strict editor containment.
- (void)kinematicsStepAt:(double)now {
  double dt = now - self.lastKinematicsAt;
  self.lastKinematicsAt = now;
  if (self.paused || !self.editorActive || self.win.size.width < 60 || self.win.size.height < 60) return;

  // Strictly verify an actual code IDE (or Halo test window) is STILL frontmost right now.
  if (![self isFrontEditorLive]) {
    [self hideAllOverlays];
    return;
  }

  // Refresh z-order window stack asynchronously at ~6 Hz on `_winQueue` (never blocks main thread).
  if (!self.lastWindowsAt || -self.lastWindowsAt.timeIntervalSinceNow > 0.16) {
    [self refreshWindowsAsyncForPid:self.pid completion:nil];
  }

  BOOL anyLive = [self.lastSwarmInfo[@"main_active"] boolValue];
  BOOL activeMotion = (self.state == TSwarming || self.state == TVoting || self.state == TArguing || anyLive);
  TStepKinematics(self.bodies, self.win, dt, now, activeMotion);

  CGFloat ph = PrimaryH();
  CGFloat fallbackScale = NSScreen.mainScreen.backingScaleFactor > 0 ? NSScreen.mainScreen.backingScaleFactor : 2.0;
  for (int i = 0; i < 3; i++) {
    NSString *a = kAgents[i];
    TCursorBody *b = self.bodies[a];
    NSPanel *p = [self panelFor:a];
    ACCursorView *v = (ACCursorView *)p.contentView;
    if (!v.info) [self setCursorStyle:a status:@"watching" badge:nil winner:NO live:NO];

    NSSize sz = self.panelSizes[a] ? [self.panelSizes[a] sizeValue] : [ACCursorView sizeFor:v.info];
    // Clamp the FULL cursor panel (arrow + status pill) strictly inside the active IDE window.
    NSPoint clampedTip = TClampTipForPanelSize(b.pos, sz, self.win);

    // Occlusion check: hide cursor if another normal window covers the IDE at either the tip or pill center.
    BOOL covered = NO;
    if (self.pid != getpid() && self.lastAllWindows.count) {
      NSPoint probes[2] = {
        clampedTip,
        NSMakePoint(MIN(NSMaxX(self.win) - 4, clampedTip.x + sz.width * 0.45),
                    MIN(NSMaxY(self.win) - 4, clampedTip.y + 18.0))
      };
      for (int k = 0; k < 2 && !covered; k++) {
        for (NSDictionary *w in self.lastAllWindows) {
          if (NSPointInRect(probes[k], [w[@"b"] rectValue])) {
            if ([w[@"pid"] intValue] != self.pid) covered = YES;
            break;
          }
        }
      }
    }
    if (covered) {
      if (p.isVisible) [p orderOut:nil];
      continue;
    }

    CGFloat scale = p.backingScaleFactor > 0 ? p.backingScaleFactor : fallbackScale;
    NSPoint origin = NSMakePoint(round((clampedTip.x - kACTipX) * scale) / scale,
                                 round((ph - clampedTip.y - (sz.height - kACTipY)) * scale) / scale);
    self.tips[a] = [NSValue valueWithPoint:clampedTip];

    BOOL sizeChanged = (fabs(p.frame.size.width - sz.width) > 0.5 || fabs(p.frame.size.height - sz.height) > 0.5);
    if (sizeChanged || v.needsDisplay || !p.isVisible) {
      [p setFrame:NSMakeRect(origin.x, origin.y, sz.width, sz.height) display:YES];
      self.lastOrigins[a] = [NSValue valueWithPoint:origin];
    } else {
      NSValue *prevVal = self.lastOrigins[a];
      NSPoint prev = prevVal ? prevVal.pointValue : NSMakePoint(-1e6, -1e6);
      if (fabs(origin.x - prev.x) >= 0.25 || fabs(origin.y - prev.y) >= 0.25) {
        // Pure GPU compositor origin blit — zero CoreGraphics redraws at 120fps!
        [p setFrameOrigin:origin];
        self.lastOrigins[a] = [NSValue valueWithPoint:origin];
      }
    }
    if (!p.isVisible) [p orderFrontRegardless];
  }
}

- (NSPoint)centerOf:(TOption *)o slot:(int)slot total:(int)total {
  NSRect f = o.frame;
  CGFloat spread = 28.0;
  CGFloat offset = (slot - (total - 1) / 2.0) * spread;
  return NSMakePoint(NSMidX(f) + offset, NSMidY(f) + 2);
}

- (NSPoint)bubbleAnchorFor:(NSArray<TOption *> *)opts {
  NSRect u = opts[0].frame;
  for (TOption *o in opts) u = NSUnionRect(u, o.frame);
  return NSMakePoint(MIN(NSMaxX(u) + 70, NSMaxX(self.win) - 390), NSMinY(u));
}

- (NSPoint)swarmBubbleAnchor {
  return NSMakePoint(MAX(NSMinX(self.win) + 16, NSMaxX(self.win) - 404), NSMinY(self.win) + 64);
}

#pragma mark Loop, Swarm Assist & Multi-IDE Live Writing

- (void)tick {
  if (self.paused) return;
  if (self.bubbleUntil && self.bubbleUntil.timeIntervalSinceNow < 0 && (self.state == TIdle || self.state == THeld)) {
    [self.bubble orderOut:nil];
    self.bubbleUntil = nil;
  }
  if (self.diffUntil && self.diffUntil.timeIntervalSinceNow < 0 && (self.state == TIdle || self.state == THeld)) {
    [self.diffPanel orderOut:nil];
    self.diffUntil = nil;
  }
  if (self.state == TVoting || self.state == TArguing || self.state == TClicking) return;

  [self scanAsyncForce:NO completion:^(NSDictionary *found) {
    if (self.paused) return;
    if (self.state == TVoting || self.state == TArguing || self.state == TClicking) return;
    if (!found) {
      if (self.state == THeld) self.state = TIdle;
      return;
    }
    NSDictionary *choice = found[@"choice"];
    if (!choice) {
      if (self.state == THeld) self.state = TIdle;
      self.current = nil;
      if (self.state == TIdle) {
        [self applyIdleCursorUpdates];
        [self maybePollSwarm];
      }
      return;
    }
    if (self.state == TSwarming) return;  // wait for active swarm round to settle or finish
    NSString *fp = [self fingerprint:choice];
    if ([self.handled containsObject:fp]) return;
    self.current = fp;
    self.choice = choice;
    NSArray<TOption *> *opts = choice[@"options"];

    if (TNeedsPersonWithContext(choice[@"question"], opts, choice[@"context"])) {
      [self.handled addObject:fp];
      self.state = THeld;
      NSRect u = opts[0].frame;
      for (int i = 0; i < 3; i++) [self move:kAgents[i] to:NSMakePoint(NSMaxX(u) + 30 + i * 26, NSMinY(u) - 14) status:@"hands off" live:NO then:nil];
      [self say:@[ @[ @"", @"This one needs you. ", @YES ], @[ @"", @"It asks for permission, so the cursors won't click it.", @NO ] ] near:NSMakePoint(NSMaxX(u) + 30, NSMinY(u) + 26) seconds:8];
      fx_trio_record(self.repo.UTF8String, [[NSString stringWithFormat:@"Left for the person (permission prompt): %@", choice[@"question"]] UTF8String]);
      return;
    }
    [self vote:choice round:1 prior:nil];
  }];
}

// Poll live per-agent sessions, shared context memory, and handoff.md @mentions every 1.5s.
- (void)maybePollSwarm {
  if (self.swarmPollInFlight || self.state != TIdle || self.pid == getpid()) return;
  if (self.lastSwarmPoll && -self.lastSwarmPoll.timeIntervalSinceNow < 1.5) return;
  self.lastSwarmPoll = [NSDate date];
  self.swarmPollInFlight = YES;
  NSString *repo = self.repo;
  dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
    char *r = fx_swarm_poll(repo.UTF8String);
    NSDictionary *res = r ? [NSJSONSerialization JSONObjectWithData:[NSData dataWithBytes:r length:strlen(r)] options:0 error:nil] : nil;
    fx_free(r);
    dispatch_async(dispatch_get_main_queue(), ^{
      self.swarmPollInFlight = NO;
      if (![res isKindOfClass:NSDictionary.class]) return;
      self.lastSwarmInfo = res;
      if (self.state != TIdle || !self.editorActive) return;
      [self applyIdleCursorUpdates];
      BOOL explicitTrig = [res[@"go_trigger"] boolValue] || [res[@"mention_trigger"] boolValue];
      if ((self.swarmEnabled || explicitTrig) && [res[@"should_assist"] boolValue]) {
        NSString *task = [res[@"main_task"] length] ? res[@"main_task"] : @"Assist active main agent";
        NSString *file = res[@"main_file"] ?: @"";
        NSString *fp = res[@"task_fp"] ?: @"";
        BOOL wantsWrite = [res[@"write_in_editor"] boolValue] || [task.lowercaseString containsString:@"@write"];
        NSString *coord = ([res[@"go_coordinator"] isKindOfClass:NSString.class] && [res[@"go_coordinator"] length])
            ? res[@"go_coordinator"] : self.coordinator;
        [self startSwarmWithTask:task file:file fp:fp writeToEditor:wantsWrite coordinator:coord allowSingleVerified:NO];
      }
    });
  });
}

// Compact Live Activity card: strictly 1-line header + 3 crisp 1-line agent rows (zero wall-of-text).
- (void)renderSwarmBubble:(TRoundCtx *)rctx {
  NSUInteger done = rctx.liveVotes.count + rctx.liveErrors.count;
  int secs = self.roundStartedAt ? MAX(0, (int)floor(-self.roundStartedAt.timeIntervalSinceNow)) : 0;
  NSString *timeStr = (secs > 0 && done < 3) ? [NSString stringWithFormat:@" · %ds", secs] : @"";
  NSString *hdr = (rctx.round >= 2)
      ? [NSString stringWithFormat:@"⚡ Quarrel R%d · %lu/3%@\n", rctx.round, (unsigned long)done, timeStr]
      : [NSString stringWithFormat:@"Ensemble · %lu/3%@\n", (unsigned long)done, timeStr];
  NSMutableArray *parts = [NSMutableArray arrayWithObject:@[ @"", hdr, @YES ]];
  if (rctx.round >= 2 && rctx.quarrelReason.length) {
    [parts addObject:@[ @"", [NSString stringWithFormat:@"%@\n", TCompactLine(rctx.quarrelReason, 44)], @NO ]];
  }
  if (rctx.verifyBanner.length) {
    [parts addObject:@[ @"", [NSString stringWithFormat:@"%@\n", TCompactLine(rctx.verifyBanner, 44)], @YES ]];
  }
  for (int i = 0; i < 3; i++) {
    NSString *a = kAgents[i];
    NSDictionary *p = rctx.liveVotes[a];
    if (p) {
      NSInteger add = [p[@"added"] integerValue], rem = [p[@"removed"] integerValue];
      NSString *stat = (add > 0 || rem > 0) ? [NSString stringWithFormat:@"+%ld/-%ld · ", (long)add, (long)rem] : @"";
      NSString *prop = TCompactLine(p[@"proposal"] ?: @"ready", 30);
      [parts addObject:@[ a, [NSString stringWithFormat:@"%@  %@%@ (%@%%)\n", AgentName(a), stat, prop, p[@"confidence"] ?: @70], @NO ]];
    } else if ([rctx.liveErrors containsObject:a]) {
      [parts addObject:@[ a, [NSString stringWithFormat:@"%@  skipped\n", AgentName(a)], @NO ]];
    } else {
      NSString *fb = rctx.round >= 2 ? @"quarrel" : @"coding";
      NSString *st = [self formatTimedStatus:rctx.liveStatus[a] fallback:fb secs:secs];
      [parts addObject:@[ a, [NSString stringWithFormat:@"%@  %@\n", AgentName(a), TCompactLine(st, 30)], @NO ]];
    }
  }
  [self say:parts near:[self swarmBubbleAnchor] seconds:0];
}

- (void)startSwarmWithTask:(NSString *)task file:(NSString *)file fp:(NSString *)fp writeToEditor:(BOOL)writeToEditor coordinator:(NSString *)coordinator allowSingleVerified:(BOOL)allowSingleVerified {
  self.state = TSwarming;
  self.voteToken++;
  NSUInteger token = self.voteToken;
  [self roamFreeWithStatus:@"starting…" live:YES];

  TRoundCtx *rctx = [TRoundCtx new];
  rctx.trio = self;
  rctx.fp = fp ?: @"";
  rctx.token = token;
  rctx.round = 1;
  rctx.isSwarm = YES;
  rctx.writeToEditor = writeToEditor;
  rctx.swarmTask = task ?: @"";
  rctx.coordinator = coordinator.length ? coordinator : (self.coordinator ?: @"antigravity");
  rctx.liveVotes = [NSMutableDictionary dictionary];
  rctx.liveStatus = [NSMutableDictionary dictionary];
  rctx.liveErrors = [NSMutableSet set];
  self.activeRound = rctx;
  self.roundStartedAt = [NSDate date];
  [self renderSwarmBubble:rctx];

  NSDictionary *req = @{
    @"repo" : self.repo,
    @"task" : task ?: @"",
    @"focus_file" : file ?: @"",
    @"app" : self.appName ?: @"editor",
    @"top_k" : @2,
    @"allow_edits" : @YES,
    @"task_fp" : fp ?: @"",
    @"coordinator" : rctx.coordinator,
    @"quarrel_on_error" : @YES,
    @"write_in_editor" : @(writeToEditor),
    @"allow_single_verified" : @(allowSingleVerified)
  };
  NSData *j = [NSJSONSerialization dataWithJSONObject:req options:0 error:nil];
  NSString *js = [[NSString alloc] initWithData:j encoding:NSUTF8StringEncoding];
  dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
    char *r = fx_swarm_run_stream(js.UTF8String, TTrioStreamCB, (__bridge void *)rctx);
    NSDictionary *res = r ? [NSJSONSerialization JSONObjectWithData:[NSData dataWithBytes:r length:strlen(r)] options:0 error:nil] : nil;
    fx_free(r);
    dispatch_async(dispatch_get_main_queue(), ^{
      if (self.voteToken == token) [self swarmFinished:res writeToEditor:writeToEditor];
    });
  });
}

// Check if the Halo VS Code/Cursor/Antigravity/Grok IDE companion extension is active in `repo`.
static BOOL TBridgeIsAlive(NSString *repo) {
  NSString *p = [repo stringByAppendingPathComponent:@".halo/bridge-alive.json"];
  NSData *d = [NSData dataWithContentsOfFile:p];
  if (!d) return NO;
  NSDictionary *j = [NSJSONSerialization JSONObjectWithData:d options:0 error:nil];
  if (![j isKindOfClass:NSDictionary.class]) return NO;
  double tsMs = [j[@"ts_ms"] doubleValue];
  double nowMs = [[NSDate date] timeIntervalSince1970] * 1000.0;
  return tsMs > 0 && fabs(nowMs - tsMs) < 35000.0;
}

// Stream verified Top-K hunks cleanly into the open editor:
// 1) If the Halo companion extension is live in VS Code/Antigravity/Cursor/Grok IDE, delegates to
//    `editor.edit()` via `.halo/editor-stream.json` for smooth inline red/green highlights + Cmd+Z undo.
// 2) Otherwise streams the verified hunk progressively line-by-line onto disk (~90ms/line) while
//    gliding the winning cursor down the canvas (zero auto-brace collisions on JetBrains/Zed/VS Code!),
//    then opens the native IDE side-by-side diff tab.
- (void)showAppliedDiffs:(NSArray<NSDictionary *> *)diffs winner:(NSString *)winner badge:(NSString *)badge duration:(double)secs {
  if (!diffs.count || ![self isFrontEditorLive]) return;
  NSDictionary *first = diffs[0];
  NSString *rel = [first[@"file"] isKindOfClass:NSString.class] ? first[@"file"] : @"";
  NSString *before = [first[@"before"] isKindOfClass:NSString.class] ? first[@"before"] : @"";
  NSString *after = [first[@"after"] isKindOfClass:NSString.class] ? first[@"after"] : @"";
  NSString *patch = [first[@"patch"] isKindOfClass:NSString.class] ? first[@"patch"] : @"";
  NSString *author = [first[@"agent"] isKindOfClass:NSString.class] ? first[@"agent"] : (winner ?: @"claude");
  long ln = [first[@"line"] longValue] ?: 1;
  NSInteger startLine = [first[@"start_line"] integerValue];
  NSInteger oldEndLine = [first[@"old_end_line"] integerValue];
  NSArray<NSString *> *remLines = [first[@"removed_lines"] isKindOfClass:NSArray.class] ? first[@"removed_lines"] : @[];
  NSArray<NSString *> *addLines = [first[@"added_lines"] isKindOfClass:NSArray.class] ? first[@"added_lines"] : @[];
  NSArray<NSDictionary *> *streamHunks = [first[@"stream_hunks"] isKindOfClass:NSArray.class] ? first[@"stream_hunks"] : @[];
  NSInteger added = [first[@"added"] integerValue];
  NSInteger removed = [first[@"removed"] integerValue];
  NSString *who = winner ?: author;
  NSString *shortName = rel.lastPathComponent ?: @"file";
  if (shortName.length > 14) shortName = [[shortName substringToIndex:13] stringByAppendingString:@"…"];

  BOOL hasNativeDiffIDE = self.appBundleId.length && (
      [self.appBundleId hasPrefix:@"com.microsoft.VSCode"] || [self.appBundleId isEqual:@"com.vscodium"] ||
      [self.appBundleId isEqual:@"com.todesktop.230313mzl4w4u92"] || [self.appBundleId isEqual:@"com.cursor.Cursor"] ||
      [self.appBundleId isEqual:@"com.google.antigravity"] || [self.appBundleId isEqual:@"com.exafunction.windsurf"] ||
      [self.appBundleId hasPrefix:@"com.jetbrains."] || [self.appBundleId isEqual:@"com.google.android.studio"] ||
      [self.appBundleId.lowercaseString containsString:@"grok"]);

  // Capture verified final bytes before progressive animation so final file is ALWAYS 100% verified.
  NSData *verifiedFinalData = after.length ? [NSData dataWithContentsOfFile:after] : nil;
  NSString *beforeStr = before.length ? [NSString stringWithContentsOfFile:before encoding:NSUTF8StringEncoding error:nil] : nil;
  NSUInteger totalStreamLines = 0;
  for (NSDictionary *h in streamHunks) totalStreamLines += [h[@"added"] count];
  if (totalStreamLines == 0) totalStreamLines = addLines.count;
  BOOL canStreamBridge = (self.editorWriteEnabled && verifiedFinalData.length > 0 && beforeStr != nil && (streamHunks.count > 0 || addLines.count > 0));
  BOOL canStreamDisk = (self.editorWriteEnabled && verifiedFinalData.length > 0 && beforeStr != nil && addLines.count > 0 && addLines.count <= 24);
  BOOL bridgeLive = hasNativeDiffIDE && TBridgeIsAlive(self.repo);

  NSRect surfaceFrame = self.lastCodeSurface ? [self.lastCodeSurface[@"frame"] rectValue] : self.win;
  NSPoint baseTip = NSMakePoint(NSMinX(surfaceFrame) + surfaceFrame.size.width * 0.42,
                                NSMinY(surfaceFrame) + surfaceFrame.size.height * 0.36);

  if (canStreamBridge && bridgeLive) {
    // Path 1: Native VS Code / Code - Insiders / Antigravity / Cursor / Grok IDE companion extension (`editor.edit()`).
    [beforeStr writeToFile:after atomically:YES encoding:NSUTF8StringEncoding error:nil];
    NSString *streamId = [NSString stringWithFormat:@"st-%lld", (long long)([[NSDate date] timeIntervalSince1970] * 1000.0)];
    NSDictionary *payload = @{
      @"id" : streamId,
      @"file" : rel,
      @"after" : after,
      @"start_line" : @(startLine),
      @"old_end_line" : @(oldEndLine),
      @"removed" : remLines,
      @"added" : addLines,
      @"hunks" : streamHunks,
      @"agent" : who,
      @"badge" : badge ?: @""
    };
    NSData *pj = [NSJSONSerialization dataWithJSONObject:payload options:0 error:nil];
    NSString *streamPath = [self.repo stringByAppendingPathComponent:@".halo/editor-stream.json"];
    [pj writeToFile:streamPath atomically:YES];

    NSUInteger steps = MIN(MAX(totalStreamLines, (NSUInteger)3), (NSUInteger)18);
    for (NSUInteger k = 0; k < steps; k++) {
      dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)((0.25 + k * 0.085) * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
        if (![self isFrontEditorLive]) return;
        NSPoint pt = NSMakePoint(baseTip.x + (k % 3) * 14.0, baseTip.y + k * 14.0);
        [self move:who to:pt status:[NSString stringWithFormat:@"writing %@:%ld", shortName, (long)(ln + (long)k)] badge:badge winner:YES live:YES then:nil];
      });
    }
    double finishDelay = 0.55 + steps * 0.085 + streamHunks.count * 0.22;
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(finishDelay * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
      if (![self isFrontEditorLive]) return;
      if (self.panels[who]) ACTap(self.panels[who]);
      [self setCursorStyle:who status:[NSString stringWithFormat:@"wrote %@ +%ld/-%ld", shortName, (long)added, (long)removed] badge:badge winner:YES live:NO];
    });
    // Guarantee verified final bytes on disk even if the extension had unsaved state.
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)((finishDelay + 1.8) * NSEC_PER_SEC)), dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
      NSData *cur = [NSData dataWithContentsOfFile:after];
      if (![cur isEqualToData:verifiedFinalData]) {
        [verifiedFinalData writeToFile:after atomically:YES];
      }
    });
    return;
  }

  if (canStreamDisk) {
    // Path 2: Progressive line-by-line streaming to disk (zero extensions, works across JetBrains, Zed, VS Code, etc.).
    NSString *bundle = self.appBundleId;
    if (bundle.length) {
      dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
        ACReveal(bundle, after, ln);
      });
    }
    NSArray<NSString *> *bLines = [beforeStr componentsSeparatedByString:@"\n"];
    NSUInteger prefCount = (NSUInteger)MAX(0, MIN(startLine, (NSInteger)bLines.count));
    NSUInteger suffStart = (NSUInteger)MAX((NSInteger)prefCount, MIN(oldEndLine, (NSInteger)bLines.count));
    NSArray<NSString *> *prefix = [bLines subarrayWithRange:NSMakeRange(0, prefCount)];
    NSArray<NSString *> *suffix = suffStart < bLines.count ? [bLines subarrayWithRange:NSMakeRange(suffStart, bLines.count - suffStart)] : @[];
    NSUInteger totalNew = addLines.count;
    NSUInteger steps = MIN(totalNew, (NSUInteger)14);

    for (NSUInteger step = 1; step <= steps; step++) {
      NSUInteger take = (step == steps) ? totalNew : (NSUInteger)ceil((double)totalNew * (double)step / (double)steps);
      dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)((step * 0.095) * NSEC_PER_SEC)), dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
        if (step == steps) {
          [verifiedFinalData writeToFile:after atomically:YES];
        } else {
          NSMutableArray<NSString *> *cur = [NSMutableArray arrayWithArray:prefix];
          [cur addObjectsFromArray:[addLines subarrayWithRange:NSMakeRange(0, take)]];
          [cur addObjectsFromArray:suffix];
          NSString *joined = [cur componentsJoinedByString:@"\n"];
          [joined writeToFile:after atomically:YES encoding:NSUTF8StringEncoding error:nil];
        }
        dispatch_async(dispatch_get_main_queue(), ^{
          if (![self isFrontEditorLive]) return;
          NSPoint pt = NSMakePoint(baseTip.x + (step % 3) * 14.0, baseTip.y + step * 14.0);
          [self move:who to:pt status:[NSString stringWithFormat:@"writing %@:%ld", shortName, (long)(ln + (long)take - 1)] badge:badge winner:YES live:YES then:nil];
        });
      });
    }
    double doneAt = (steps + 1) * 0.095 + 0.15;
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(doneAt * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
      if (![self isFrontEditorLive]) return;
      if (self.panels[who]) ACTap(self.panels[who]);
      [self setCursorStyle:who status:[NSString stringWithFormat:@"wrote %@ +%ld/-%ld", shortName, (long)added, (long)removed] badge:badge winner:YES live:NO];
      if (self.liveDiffEnabled && hasNativeDiffIDE && after.length && before.length) {
        NSString *b = self.appBundleId;
        dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
          ACOpenDiff(b, before, after, ln);
        });
      } else if (self.liveDiffEnabled && !hasNativeDiffIDE && patch.length) {
        [self.diffPanel showDiff:patch title:[NSString stringWithFormat:@"%@ (%@)", shortName, AgentName(author)]
                           agent:author added:added removed:removed inWindow:self.win];
        self.diffUntil = secs > 0 ? [NSDate dateWithTimeIntervalSinceNow:secs] : [NSDate distantFuture];
      }
    });
    return;
  }

  // Fallback for multi-hunk / large edits: open native IDE diff tab directly (or compact diff card on Zed/Xcode).
  if (self.liveDiffEnabled) {
    if (hasNativeDiffIDE && after.length) {
      NSString *bundle = self.appBundleId;
      NSUInteger limit = MIN(diffs.count, (NSUInteger)3);
      for (NSUInteger idx = 0; idx < limit; idx++) {
        NSDictionary *d = diffs[idx];
        NSString *bPath = [d[@"before"] isKindOfClass:NSString.class] ? d[@"before"] : @"";
        NSString *aPath = [d[@"after"] isKindOfClass:NSString.class] ? d[@"after"] : @"";
        long dLine = [d[@"line"] longValue] ?: 1;
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(idx * 0.45 * NSEC_PER_SEC)), dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
          ACOpenDiff(bundle, bPath, aPath, dLine);
        });
      }
    } else if (patch.length) {
      [self.diffPanel showDiff:patch title:[NSString stringWithFormat:@"%@ (%@)", shortName, AgentName(author)]
                         agent:author added:added removed:removed inWindow:self.win];
      self.diffUntil = secs > 0 ? [NSDate dateWithTimeIntervalSinceNow:secs] : [NSDate distantFuture];
    }
  }
  if (self.editorWriteEnabled && rel.length) {
    [self move:who to:baseTip status:[NSString stringWithFormat:@"diff %@ +%ld/-%ld", shortName, (long)added, (long)removed] badge:badge winner:YES live:YES then:^{
      if (self.panels[who]) ACTap(self.panels[who]);
    }];
  }
}

// Reveal a repo-relative edited file at `line` inside whichever IDE is frontmost (VS Code, Antigravity,
// JetBrains IDEs, Zed, Cursor, Grok IDE) and glide the winning cursor onto its editor canvas/caret.
- (void)revealAndGlideToEditedFile:(NSString *)relPath line:(long)line by:(NSString *)agent badge:(NSString *)badge {
  if (!self.editorWriteEnabled || !self.editorActive || !relPath.length) return;
  NSString *fullPath = [relPath hasPrefix:@"/"] ? relPath : [self.repo stringByAppendingPathComponent:relPath];
  if (self.appBundleId.length && [NSFileManager.defaultManager fileExistsAtPath:fullPath]) {
    ACReveal(self.appBundleId, fullPath, MAX(1L, line));
  }
  NSString *shortName = relPath.lastPathComponent;
  if (shortName.length > 14) shortName = [[shortName substringToIndex:13] stringByAppendingString:@"…"];
  NSString *status = line > 1 ? [NSString stringWithFormat:@"wrote %@:%ld", shortName, line]
                              : [NSString stringWithFormat:@"writing %@", shortName];
  pid_t pid = self.pid;
  NSRect win = self.win;
  NSDictionary *surface = self.lastCodeSurface;
  dispatch_async(_axQueue, ^{
    NSRect caret = NSZeroRect;
    NSPoint tip = surface ? NSMakePoint(NSMidX([surface[@"frame"] rectValue]), NSMidY([surface[@"frame"] rectValue]))
                          : NSMakePoint(NSMidX(win), NSMidY(win));
    if (ACCaret(pid, &caret) && NSPointInRect(caret.origin, NSInsetRect(win, -4, -4))) {
      tip = NSMakePoint(caret.origin.x + 4, NSMidY(caret));
    }
    dispatch_async(dispatch_get_main_queue(), ^{
      if (self.editorActive && self.pid == pid) {
        [self move:agent to:tip status:status badge:badge winner:YES live:YES then:^{
          if (self.panels[agent]) ACTap(self.panels[agent]);
        }];
      }
    });
  });
}

// Asynchronous, non-blocking live character-by-character typing engine across VS Code, Antigravity,
// JetBrains IDEs, Zed, Cursor, and Grok IDE. Never blocks the 120Hz animation loop, never moves
// the person's mouse, and immediately yields if the user moves their mouse or switches windows.
- (void)streamTypeText:(NSString *)text intoPid:(pid_t)pid agent:(NSString *)agent badge:(NSString *)badge
          shiftNewline:(BOOL)shiftNewline trackCaret:(BOOL)trackCaret completion:(void (^)(BOOL completed))done {
  if (!text.length || pid <= 0) { if (done) done(NO); return; }
  NSUInteger total = text.length;
  __block NSUInteger idx = 0;
  __block BOOL cancelled = NO;

  CGEventSourceRef src = CGEventSourceCreate(kCGEventSourceStateHIDSystemState);
  dispatch_source_t timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, _axQueue);
  dispatch_source_set_timer(timer, DISPATCH_TIME_NOW, (uint64_t)(18 * NSEC_PER_MSEC), (uint64_t)(4 * NSEC_PER_MSEC));
  dispatch_source_set_event_handler(timer, ^{
    if (cancelled || idx >= total) {
      dispatch_source_cancel(timer);
      return;
    }
    // Yield immediately if user moved their mouse.
    CFTimeInterval mouseIdle = CGEventSourceSecondsSinceLastEventType(kCGEventSourceStateCombinedSessionState, kCGEventMouseMoved);
    if (mouseIdle < 0.22) {
      cancelled = YES;
      dispatch_source_cancel(timer);
      return;
    }
    // Check on main thread isn't needed per-char if we check paused/frontmost smoothly every 4 chars.
    UniChar ch = [text characterAtIndex:idx];
    TPostCharToPid(src, pid, ch, shiftNewline);
    idx++;

    if (trackCaret && (idx % 5 == 0 || idx == total)) {
      NSRect caret = NSZeroRect;
      BOOL hasCaret = ACCaret(pid, &caret);
      NSUInteger curIdx = idx;
      dispatch_async(dispatch_get_main_queue(), ^{
        if (self.paused || !self.editorActive || NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier != pid) {
          cancelled = YES;
          return;
        }
        if (hasCaret && NSPointInRect(caret.origin, NSInsetRect(self.win, -4, -4))) {
          TCursorBody *b = self.bodies[agent];
          if (b && b.pinned) {
            b.target = TClampInWindow(NSMakePoint(caret.origin.x + 6, NSMidY(caret)), self.win);
          }
        }
        int pct = (int)MIN(100, (curIdx * 100) / MAX(total, (NSUInteger)1));
        [self setCursorStyle:agent status:[NSString stringWithFormat:@"writing %d%%", pct] badge:badge winner:YES live:YES];
      });
    }
  });
  dispatch_source_set_cancel_handler(timer, ^{
    if (src) CFRelease(src);
    BOOL ok = (!cancelled && idx >= total);
    dispatch_async(dispatch_get_main_queue(), ^{
      if (done) done(ok);
    });
  });
  dispatch_resume(timer);
}

- (void)swarmFinished:(NSDictionary *)res writeToEditor:(BOOL)writeToEditor {
  self.activeRound = nil;
  self.roundStartedAt = nil;
  BOOL accepted = [res[@"accepted"] boolValue];
  NSInteger agreedVotes = [res[@"agreed_votes"] integerValue];
  NSArray *topK = [res[@"top_k"] isKindOfClass:NSArray.class] ? res[@"top_k"] : @[];
  NSArray *applied = [res[@"applied"] isKindOfClass:NSArray.class] ? res[@"applied"] : @[];
  NSArray *hunks = [res[@"applied_hunks"] isKindOfClass:NSArray.class] ? res[@"applied_hunks"] : @[];
  NSArray *appliedDiffs = [res[@"applied_diffs"] isKindOfClass:NSArray.class] ? res[@"applied_diffs"] : @[];
  NSString *winner = [res[@"winner"] isKindOfClass:NSString.class] ? res[@"winner"] : nil;
  NSArray *props = [res[@"proposals"] isKindOfClass:NSArray.class] ? res[@"proposals"] : @[];
  NSDictionary *verify = [res[@"verify"] isKindOfClass:NSDictionary.class] ? res[@"verify"] : nil;
  int qRounds = [res[@"quarrel_rounds"] intValue];
  NSString *editorCode = [res[@"editor_code"] isKindOfClass:NSString.class] ? res[@"editor_code"] : @"";

  if (topK.count) {
    NSDictionary *top1 = topK[0];
    NSArray *topAgents = [top1[@"agents"] isKindOfClass:NSArray.class] ? top1[@"agents"] : @[];
    NSString *badge = [NSString stringWithFormat:@"%lu/%lu", (unsigned long)topAgents.count, (unsigned long)MAX(props.count, (NSUInteger)1)];
    for (int i = 0; i < 3; i++) {
      NSString *a = kAgents[i];
      BOOL isTop = accepted && [topAgents containsObject:a];
      BOOL isWin = accepted && winner && [a isEqual:winner];
      [self setCursorStyle:a status:(isTop ? @"accepted ✓" : (accepted ? @"voted" : @"split")) badge:(isTop ? badge : nil) winner:isWin live:NO];
      if (isWin && self.panels[a]) ACTap(self.panels[a]);
    }
    NSString *titleHdr = accepted
        ? [NSString stringWithFormat:@"✓ Accepted · Top-1 (%ld/%lu agree)%@\n", (long)agreedVotes, (unsigned long)MAX(props.count, (NSUInteger)1), qRounds >= 2 ? @" · R2" : @""]
        : @"✗ Held — no Top-K agreement\n";
    NSMutableArray *parts = [NSMutableArray arrayWithObject:@[ @"", titleHdr, @YES ]];
    for (NSDictionary *item in topK) {
      NSArray *ags = [item[@"agents"] isKindOfClass:NSArray.class] ? item[@"agents"] : @[];
      NSString *lead = ags.firstObject ?: @"";
      NSMutableArray *names = [NSMutableArray array];
      for (NSString *ag in ags) [names addObject:AgentName(ag)];
      [parts addObject:@[ lead, [NSString stringWithFormat:@"#%@ (%@): %@\n", item[@"option"], [names componentsJoinedByString:@"+"], TCompactLine(item[@"label"] ?: @"", 34)], @NO ]];
    }
    if (accepted && applied.count) {
      NSMutableArray *shortFiles = [NSMutableArray array];
      for (NSString *f in applied) [shortFiles addObject:f.lastPathComponent];
      [parts addObject:@[ @"", [NSString stringWithFormat:@"Saved: %@\n", [shortFiles componentsJoinedByString:@", "]], @YES ]];
      if (appliedDiffs.count) {
        [self showAppliedDiffs:appliedDiffs winner:winner badge:badge duration:16.0];
      } else if (self.editorWriteEnabled && winner.length) {
        NSDictionary *firstHunk = [hunks.firstObject isKindOfClass:NSString.class] ? nil : ([hunks.firstObject isKindOfClass:NSDictionary.class] ? hunks.firstObject : nil);
        NSString *rel = [firstHunk[@"file"] isKindOfClass:NSString.class] ? firstHunk[@"file"] : applied.firstObject;
        long ln = firstHunk ? [firstHunk[@"line"] longValue] : 1;
        [self revealAndGlideToEditedFile:rel line:ln by:winner badge:badge];
      }
    }
    if ([verify[@"ran"] boolValue]) {
      BOOL vok = [verify[@"ok"] boolValue];
      [parts addObject:@[ @"", [NSString stringWithFormat:@"%@ %@\n", vok ? @"✓" : @"✗", TCompactLine(verify[@"summary"] ?: @"", 40)], @YES ]];
    }
    [self say:parts near:[self swarmBubbleAnchor] seconds:9];

    // Strict Top-K acceptance rule: only write directly into editor or post accepted consensus when agreed!
    if (accepted && self.editorActive && winner.length && [top1[@"label"] length]) {
      NSMutableArray *names = [NSMutableArray array];
      for (NSString *ag in topAgents) [names addObject:AgentName(ag)];
      NSString *label = top1[@"label"];
      if (writeToEditor && self.editorWriteEnabled && !TIsZeusRepo(self.repo) && applied.count == 0 && editorCode.length) {
        NSString *payload = [NSString stringWithFormat:@"\n%@\n", editorCode];
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(0.7 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
          [self writeCodeInEditor:payload by:winner badge:badge retries:0];
        });
        return;
      }
      if (self.chatWriteEnabled && self.lastChatComposer) {
        NSString *chatMsg = [NSString stringWithFormat:@"[Halo Top-1 Accepted · %@ (%@)]: %@",
                             [names componentsJoinedByString:@"+"], badge, TCompactLine(label, 140)];
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(0.8 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
          [self writeOverChatAndSend:chatMsg by:winner badge:badge retries:0];
        });
        return;
      }
    }
  } else {
    [self say:@[ @[ @"", @"Ensemble finished — no proposals.", @YES ] ] near:[self swarmBubbleAnchor] seconds:4];
  }
  dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2.5 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
    if (self.state == TSwarming) {
      self.state = TIdle;
      [self applyIdleCursorUpdates];
    }
  });
}

// Glide the winning crowned cursor directly onto the frontmost editor's active code pane (VS Code,
// Antigravity, JetBrains IDEs, Zed, Cursor, Grok IDE) and live-type character-by-character while
// smoothly tracking the live caret at 120Hz (never moving the person's mouse, never touching Zeus).
- (void)writeCodeInEditor:(NSString *)code by:(NSString *)agent badge:(NSString *)badge retries:(int)retries {
  if (!self.editorWriteEnabled || !self.editorActive || !code.length || TIsZeusRepo(self.repo)) {
    self.state = TIdle; [self applyIdleCursorUpdates]; return;
  }
  [self scanAsyncForce:YES completion:^(NSDictionary *now) {
    NSDictionary *surface = self.lastCodeSurface;
    if (!now || !surface || NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier != self.pid) {
      self.state = TIdle; [self applyIdleCursorUpdates]; return;
    }
    if (ACIdle() < 1.5) {
      if (retries < 4) {
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.0 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
          [self writeCodeInEditor:code by:agent badge:badge retries:retries + 1];
        });
      } else {
        self.state = TIdle; [self applyIdleCursorUpdates];
      }
      return;
    }
    NSRect surfFrame = [surface[@"frame"] rectValue];
    NSRect curWin = self.win;
    id surfEl = surface[@"el"];
    pid_t pid = self.pid;
    dispatch_async(self->_axQueue, ^{
      NSRect caret = NSZeroRect;
      NSPoint tip = NSMakePoint(NSMidX(surfFrame), NSMidY(surfFrame));
      if (ACCaret(pid, &caret) && NSPointInRect(caret.origin, NSInsetRect(curWin, -4, -4))) {
        tip = NSMakePoint(caret.origin.x + 6, NSMidY(caret));
      }
      dispatch_async(dispatch_get_main_queue(), ^{
        [self move:agent to:tip status:@"writing code" badge:badge winner:YES live:YES then:^{
          if (self.panels[agent]) ACTap(self.panels[agent]);
          if (surfEl) {
            AXUIElementRef el = (__bridge AXUIElementRef)surfEl;
            AXUIElementSetAttributeValue(el, kAXFocusedAttribute, kCFBooleanTrue);
            AXUIElementPerformAction(el, kAXPressAction);
          }
          dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(0.06 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
            if (NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier != pid) {
              self.state = TIdle; [self applyIdleCursorUpdates]; return;
            }
            [self streamTypeText:code intoPid:pid agent:agent badge:badge shiftNewline:NO trackCaret:YES completion:^(BOOL ok) {
              if (ok && self.panels[agent]) ACTap(self.panels[agent]);
              fx_trio_record(self.repo.UTF8String, [[NSString stringWithFormat:@"%@ wrote in %@ editor%@",
                                                     AgentName(agent), self.appName ?: @"editor", ok ? @"" : @" (yielded)"] UTF8String]);
              dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.2 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
                self.state = TIdle;
                [self applyIdleCursorUpdates];
              });
            }];
          });
        }];
      });
    });
  }];
}

// Glide the winning crowned cursor onto the frontmost editor's chat composer (VS Code, Antigravity,
// JetBrains AI, Zed Agent, Cursor, Grok IDE), live-type character-by-character without blocking
// the 120Hz loop, and submit via AXPress or Return.
- (void)writeOverChatAndSend:(NSString *)msg by:(NSString *)agent badge:(NSString *)badge retries:(int)retries {
  if (!self.chatWriteEnabled || !self.editorActive || !msg.length) {
    self.state = TIdle; [self applyIdleCursorUpdates]; return;
  }
  if (self.lastChatPostAt && -self.lastChatPostAt.timeIntervalSinceNow < 30.0) {
    self.state = TIdle; [self applyIdleCursorUpdates]; return;
  }
  if ([self.postedChatMsgs containsObject:msg]) {
    self.state = TIdle; [self applyIdleCursorUpdates]; return;
  }
  [self scanAsyncForce:YES completion:^(NSDictionary *now) {
    NSDictionary *composer = self.lastChatComposer;
    if (!now || !composer || NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier != self.pid) {
      self.state = TIdle; [self applyIdleCursorUpdates]; return;
    }
    if (ACIdle() < 1.5) {
      if (retries < 4) {
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.0 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
          [self writeOverChatAndSend:msg by:agent badge:badge retries:retries + 1];
        });
      } else {
        self.state = TIdle; [self applyIdleCursorUpdates];
      }
      return;
    }

    TOption *sendBtn = composer[@"send"];
    BOOL useReturn = [composer[@"useReturn"] boolValue];
    NSRect inputFrame = [composer[@"inputFrame"] rectValue];
    id inputEl = composer[@"inputEl"];
    if (sendBtn && !NSContainsRect(NSInsetRect(self.win, -2, -2), sendBtn.frame)) {
      self.state = TIdle; [self applyIdleCursorUpdates]; return;
    }

    [self.postedChatMsgs addObject:msg];
    self.lastChatPostAt = [NSDate date];
    pid_t pid = self.pid;
    NSPoint inputTip = NSMakePoint(NSMidX(inputFrame), NSMidY(inputFrame));
    [self move:agent to:inputTip status:@"writing chat" badge:badge winner:YES live:YES then:^{
      if (inputEl) {
        AXUIElementRef el = (__bridge AXUIElementRef)inputEl;
        AXUIElementSetAttributeValue(el, kAXFocusedAttribute, kCFBooleanTrue);
        AXUIElementPerformAction(el, kAXPressAction);
      }
      dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(0.05 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
        if (NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier != pid) {
          self.state = TIdle; [self applyIdleCursorUpdates]; return;
        }
        [self streamTypeText:msg intoPid:pid agent:agent badge:badge shiftNewline:YES trackCaret:YES completion:^(BOOL ok) {
          if (!ok || NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier != pid) {
            self.state = TIdle; [self applyIdleCursorUpdates]; return;
          }
          if (useReturn || !sendBtn) {
            if (self.panels[agent]) ACTap(self.panels[agent]);
            TSendReturnToPid(pid);
            fx_trio_record(self.repo.UTF8String, [[NSString stringWithFormat:@"%@ posted swarm message to %@ chat: %@", AgentName(agent), self.appName ?: @"editor", msg] UTF8String]);
            dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.1 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
              self.state = TIdle; [self applyIdleCursorUpdates];
            });
            return;
          }
          dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(0.22 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
            NSPoint sendTip = NSMakePoint(NSMidX(sendBtn.frame), NSMidY(sendBtn.frame));
            [self move:agent to:sendTip status:@"sends chat" badge:badge winner:YES live:YES then:^{
              if (self.panels[agent]) ACTap(self.panels[agent]);
              if (sendBtn.element && NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier == pid) {
                AXUIElementPerformAction((__bridge AXUIElementRef)sendBtn.element, kAXPressAction);
              }
              fx_trio_record(self.repo.UTF8String, [[NSString stringWithFormat:@"%@ posted swarm message to %@ chat: %@", AgentName(agent), self.appName ?: @"editor", msg] UTF8String]);
              dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.1 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
                self.state = TIdle;
                [self applyIdleCursorUpdates];
              });
            }];
          });
        }];
      });
    }];
  }];
}

- (NSString *)fingerprint:(NSDictionary *)c {
  NSMutableArray *t = [NSMutableArray arrayWithObject:c[@"question"] ?: @""];
  for (TOption *o in c[@"options"]) [t addObject:o.text ?: @""];
  return [t componentsJoinedByString:@"\n"];
}

// Find the focused container (AXWebArea, AXScrollArea, AXSheet, AXDialog, or AXTextArea) to scan first.
static AXUIElementRef TFocusedSubtree(AXUIElementRef app, BOOL *isTextAreaOut) {
  if (isTextAreaOut) *isTextAreaOut = NO;
  CFTypeRef focused = NULL;
  if (AXUIElementCopyAttributeValue(app, kAXFocusedUIElementAttribute, &focused) != kAXErrorSuccess || !focused) return NULL;
  if (CFGetTypeID(focused) != AXUIElementGetTypeID()) { CFRelease(focused); return NULL; }
  AXUIElementRef cur = (AXUIElementRef)focused;
  NSString *firstRole = ACAXString(cur, kAXRoleAttribute) ?: @"";
  if ([firstRole isEqual:@"AXTextArea"]) {
    if (isTextAreaOut) *isTextAreaOut = YES;
    return cur;
  }
  AXUIElementRef best = NULL;
  for (int hop = 0; hop < 18 && cur; hop++) {
    NSString *role = ACAXString(cur, kAXRoleAttribute) ?: @"";
    if ([role isEqual:@"AXWebArea"] || [role isEqual:@"AXSheet"] || [role isEqual:@"AXDialog"]) {
      if (best) CFRelease(best);
      best = (AXUIElementRef)CFRetain(cur);
      break;
    }
    if (!best && [role isEqual:@"AXScrollArea"]) {
      best = (AXUIElementRef)CFRetain(cur);
    }
    CFTypeRef parent = NULL;
    if (AXUIElementCopyAttributeValue(cur, kAXParentAttribute, &parent) == kAXErrorSuccess && parent && CFGetTypeID(parent) == AXUIElementGetTypeID()) {
      CFRelease(cur);
      cur = (AXUIElementRef)parent;
    } else {
      if (parent) CFRelease(parent);
      break;
    }
  }
  if (cur) CFRelease(cur);
  return best;
}

static BOOL TFramesClose(NSRect a, NSRect b) {
  return fabs(a.origin.x - b.origin.x) <= 6 && fabs(a.origin.y - b.origin.y) <= 6 &&
         fabs(a.size.width - b.size.width) <= 8 && fabs(a.size.height - b.size.height) <= 8;
}

// Pick the AXWindow matching `win`, preferring focused/main window first.
static AXUIElementRef TMatchWindow(AXUIElementRef app, NSRect win) {
  CFStringRef singleAttrs[2] = { kAXFocusedWindowAttribute, kAXMainWindowAttribute };
  for (int i = 0; i < 2; i++) {
    CFTypeRef w = NULL;
    if (AXUIElementCopyAttributeValue(app, singleAttrs[i], &w) == kAXErrorSuccess && w && CFGetTypeID(w) == AXUIElementGetTypeID()) {
      NSRect f;
      if (ACAXFrame((AXUIElementRef)w, &f) && TFramesClose(f, win)) return (AXUIElementRef)w;
    }
    if (w) CFRelease(w);
  }
  CFTypeRef wins = NULL;
  AXUIElementRef matched = NULL;
  if (AXUIElementCopyAttributeValue(app, kAXWindowsAttribute, &wins) == kAXErrorSuccess && wins && CFGetTypeID(wins) == CFArrayGetTypeID()) {
    for (CFIndex i = 0; i < CFArrayGetCount(wins); i++) {
      NSRect f;
      AXUIElementRef aw = (AXUIElementRef)CFArrayGetValueAtIndex(wins, i);
      if (ACAXFrame(aw, &f) && TFramesClose(f, win)) {
        matched = (AXUIElementRef)CFRetain(aw);
        break;
      }
    }
  }
  if (wins) CFRelease(wins);
  return matched;
}

static NSDictionary *TScanTextAreas(NSArray *textAreas, NSRect win) {
  for (NSDictionary *ta in textAreas) {
    if (ta[@"term"] && ![ta[@"term"] boolValue]) continue;
    AXUIElementRef el = (__bridge AXUIElementRef)ta[@"el"];
    NSRect af = [ta[@"f"] rectValue];
    NSString *val = ACAXString(el, kAXValueAttribute);
    if (!val.length) continue;
    NSDictionary *tc = TParseTerminalText(val, af, el, win);
    if (tc) return tc;
  }
  return nil;
}

// Asynchronous off-main-thread editor scan: zero AX or WindowServer stalls on the 120Hz UI thread.
// Strictly code editors only (VS Code, Antigravity, JetBrains, Zed, Cursor, Grok IDE, etc.); never
// monitors non-editor apps or inactive concurrent tabs.
- (void)scanAsyncForce:(BOOL)force completion:(void (^)(NSDictionary *found))done {
  NSRunningApplication *front = NSWorkspace.sharedWorkspace.frontmostApplication;
  if (front.processIdentifier == getpid()) {
    if (!self.testWindow.isVisible || !self.testWindow.isKeyWindow) { [self hidePointers]; if (done) done(nil); return; }
    NSRect cf = self.testWindow.frame;
    self.win = NSMakeRect(cf.origin.x, PrimaryH() - NSMaxY(cf), cf.size.width, cf.size.height);
    self.pid = getpid();
    self.appName = @"Halo test";
    self.appBundleId = NSBundle.mainBundle.bundleIdentifier ?: @"";
    self.editorActive = YES;
    NSMutableArray *opts = [NSMutableArray array];
    NSString *q = @"";
    for (NSView *v in self.testWindow.contentView.subviews) {
      if ([v isKindOfClass:NSButton.class]) {
        NSButton *b = (NSButton *)v;
        NSRect sf = [self.testWindow convertRectToScreen:[b convertRect:b.bounds toView:nil]];
        TOption *o = [TOption new];
        NSString *rest = nil;
        int n = TNumber(b.title, &rest);
        o.text = rest ?: b.title;
        o.digit = n ?: (int)b.tag;
        o.frame = NSMakeRect(sf.origin.x, PrimaryH() - NSMaxY(sf), sf.size.width, sf.size.height);
        o.element = b;
        [opts addObject:o];
      } else if ([v isKindOfClass:NSTextField.class]) {
        q = ((NSTextField *)v).stringValue;
      }
    }
    [opts sortUsingComparator:^NSComparisonResult(TOption *a, TOption *b) { return [@(a.frame.origin.y) compare:@(b.frame.origin.y)]; }];
    if (done) done(@{@"choice" : @{@"question" : q, @"options" : opts}});
    return;
  }

  // Strictly code editors only: cursors never appear in or monitor non-editor apps (including Antigravity App chat).
  BOOL isEd = ACIsEditorApp(front);
  if (!isEd) {
    [self detachObserver];
    [self hideAllOverlays];
    if (done) done(nil);
    return;
  }

  pid_t fpid = front.processIdentifier;
  NSString *fname = front.localizedName ?: @"editor";
  NSString *fbundle = front.bundleIdentifier ?: @"";
  BOOL needWin = (fpid != self.pid || self.win.size.width < 60 || !self.lastWindowsAt || -self.lastWindowsAt.timeIntervalSinceNow > 0.35);

  void (^proceedWithWin)(BOOL, NSRect) = ^(BOOL found, NSRect winRect) {
    if (!found || winRect.size.width < 60 || winRect.size.height < 60) {
      [self hideAllOverlays];
      if (done) done(nil);
      return;
    }
    self.win = winRect;
    self.pid = fpid;
    self.lastTargetPid = fpid;
    self.appName = fname;
    self.appBundleId = fbundle;
    self.lastTargetName = fname;
    self.editorActive = YES;

    if (!AXIsProcessTrusted()) {
      NSString *repoCopy = self.repo;
      dispatch_async(self->_axQueue, ^{
        TWriteScanDiag(repoCopy, fname, fpid, winRect, NO, @[], @[], @[], 0, nil);
      });
      if (done) done(@{});
      return;
    }

    [self attachObserverForPid:fpid];

    // Return cached AX scan when AXObserver saw no changes and cache is fresh (< 5s).
    if (!force && !self.axDirty && self.cachedScan && self.cachedPid == fpid &&
        TFramesClose(self.cachedWin, winRect) && self.cachedAt && -self.cachedAt.timeIntervalSinceNow < 5.0) {
      if (done) done(self.cachedScan);
      return;
    }

    // Coalesce overlapping background AX polls so `_axQueue` never backs up.
    if (self->_axScanInFlight && !force) return;
    self->_axScanInFlight = YES;

    NSString *repoCopy = self.repo;
    dispatch_async(self->_axQueue, ^{
      AXUIElementRef app = AXUIElementCreateApplication(fpid);
      AXUIElementSetMessagingTimeout(app, 0.45);
      NSRect winInset = NSInsetRect(winRect, -2, -2);
      NSDictionary *choice = nil;

      // Fast path: check focused subtree inside the active editor window first (never other tabs).
      BOOL focusedIsTA = NO;
      AXUIElementRef focusedRoot = TFocusedSubtree(app, &focusedIsTA);
      NSMutableArray *diagButtons = [NSMutableArray array], *diagTexts = [NSMutableArray array], *diagTextAreas = [NSMutableArray array];
      int diagBudget = 8000;
      if (focusedRoot) {
        if (focusedIsTA && TIsTerminalTextArea(focusedRoot)) {
          NSRect af = NSZeroRect;
          if (ACAXFrame(focusedRoot, &af) && NSIntersectsRect(winInset, af)) {
            NSString *val = ACAXString(focusedRoot, kAXValueAttribute);
            if (val.length) choice = TParseTerminalText(val, af, focusedRoot, winInset);
          }
        } else if (!focusedIsTA) {
          int fbudget = 3000;
          TWalk(focusedRoot, winInset, 0, NO, diagButtons, diagTexts, diagTextAreas, NO, NULL, &fbudget);
          choice = TFindChoice(diagButtons, diagTexts);
          if (!choice && diagTextAreas.count) choice = TScanTextAreas(diagTextAreas, winInset);
        }
      }

      // Active front window walk only (never enumerates background windows or inactive tabs).
      if (!choice) {
        AXUIElementRef aw = TMatchWindow(app, winRect);
        if (aw) {
          int budget = 8000;
          TWalk(aw, winInset, 0, NO, diagButtons, diagTexts, diagTextAreas, NO, focusedIsTA ? NULL : focusedRoot, &budget);
          diagBudget = budget;
          choice = TFindChoice(diagButtons, diagTexts);
          if (!choice && diagTextAreas.count) choice = TScanTextAreas(diagTextAreas, winInset);
          CFRelease(aw);
        }
      }

      NSDictionary *chatComposer = TFindChatComposer(diagButtons, diagTextAreas, winRect);
      NSDictionary *codeSurface = TFindCodeSurface(diagTextAreas, winRect, chatComposer);
      TWriteScanDiag(repoCopy, fname, fpid, winRect, YES, diagButtons, diagTexts, diagTextAreas, diagBudget, choice);

      if (focusedRoot) CFRelease(focusedRoot);
      CFRelease(app);

      NSDictionary *res = choice ? @{@"choice" : choice} : @{};
      dispatch_async(dispatch_get_main_queue(), ^{
        self->_axScanInFlight = NO;
        if (NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier != fpid) {
          if (done) done(nil);
          return;
        }
        self.lastChatComposer = chatComposer;
        self.lastCodeSurface = codeSurface;
        self.cachedScan = res;
        self.cachedWin = winRect;
        self.cachedPid = fpid;
        self.cachedAt = [NSDate date];
        self.axDirty = NO;
        if (done) done(res);
      });
    });
  };

  if (needWin) {
    [self refreshWindowsAsyncForPid:fpid completion:proceedWithWin];
  } else {
    proceedWithWin(YES, self.win);
  }
}

#pragma mark Voting & Live Streaming Bubble

- (void)renderLiveBubble:(TRoundCtx *)rctx {
  NSArray<TOption *> *opts = rctx.choice[@"options"];
  NSUInteger answered = rctx.liveVotes.count + rctx.liveErrors.count;
  int secs = self.roundStartedAt ? MAX(0, (int)floor(-self.roundStartedAt.timeIntervalSinceNow)) : 0;
  NSString *timeStr = (secs > 0 && answered < 3) ? [NSString stringWithFormat:@" · %ds", secs] : @"";
  NSString *hdr = rctx.round == 1
      ? [NSString stringWithFormat:@"Thinking… (%lu/3%@)\n", (unsigned long)answered, timeStr]
      : [NSString stringWithFormat:@"Round 2 — arguing it out… (%lu/3%@)\n", (unsigned long)answered, timeStr];
  NSMutableArray *parts = [NSMutableArray arrayWithObject:@[ @"", hdr, @YES ]];
  for (int i = 0; i < 3; i++) {
    NSString *a = kAgents[i];
    NSDictionary *v = rctx.liveVotes[a];
    if (v) {
      NSString *why = [v[@"why"] length] ? v[@"why"] : @"picked";
      NSNumber *prev = rctx.priorPicks[a];
      NSString *delta = (rctx.round == 2 && prev && prev.intValue != [v[@"pick"] intValue])
          ? [NSString stringWithFormat:@" (was %@)", prev] : @"";
      [parts addObject:@[ a, [NSString stringWithFormat:@"%@ → %@%@: %@\n", AgentName(a), v[@"pick"], delta, why], @NO ]];
    } else if ([rctx.liveErrors containsObject:a]) {
      [parts addObject:@[ a, [NSString stringWithFormat:@"%@ · no pick\n", AgentName(a)], @NO ]];
    } else {
      NSNumber *prev = rctx.priorPicks[a];
      NSString *fallback = (rctx.round == 2 && prev)
          ? [NSString stringWithFormat:@"arguing (was #%@)", prev]
          : (rctx.round == 1 ? @"thinking" : @"arguing");
      NSString *st = [self formatTimedStatus:rctx.liveStatus[a] fallback:fallback secs:secs];
      [parts addObject:@[ a, [NSString stringWithFormat:@"%@ · %@\n", AgentName(a), st], @NO ]];
    }
  }
  [self say:parts near:[self bubbleAnchorFor:opts] seconds:0];
}

- (void)layoutLiveCursors:(TRoundCtx *)rctx {
  NSArray<TOption *> *opts = rctx.choice[@"options"];
  NSMutableDictionary<NSNumber *, NSMutableArray<NSString *> *> *byPick = [NSMutableDictionary dictionary];
  for (int i = 0; i < 3; i++) {
    NSString *a = kAgents[i];
    NSDictionary *v = rctx.liveVotes[a];
    if (!v) continue;
    int pick = [v[@"pick"] intValue];
    if (pick < 1 || pick > (int)opts.count) continue;
    if (!byPick[@(pick)]) byPick[@(pick)] = [NSMutableArray array];
    [byPick[@(pick)] addObject:a];
  }
  NSUInteger totalVotes = rctx.liveVotes.count;
  for (NSNumber *pk in byPick) {
    NSArray<NSString *> *group = byPick[pk];
    NSString *badge = totalVotes > 0 ? [NSString stringWithFormat:@"%lu/%lu", (unsigned long)group.count, (unsigned long)MAX(totalVotes, (NSUInteger)3)] : nil;
    for (NSUInteger s = 0; s < group.count; s++) {
      NSString *a = group[s];
      [self move:a to:[self centerOf:opts[pk.intValue - 1] slot:(int)s total:(int)group.count]
          status:[NSString stringWithFormat:@"#%d", pk.intValue] badge:badge winner:NO live:NO then:nil];
    }
  }
}

- (void)handleStreamEvent:(NSDictionary *)ev roundCtx:(TRoundCtx *)rctx {
  if (rctx.token != self.voteToken) return;
  NSString *kind = ev[@"event"];
  int secs = self.roundStartedAt ? MAX(0, (int)floor(-self.roundStartedAt.timeIntervalSinceNow)) : 0;

  // Handle round-level ensemble events (applied, rollback, verify & debug quarrel) before checking per-agent field.
  if (rctx.isSwarm && self.state == TSwarming) {
    if ([kind isEqual:@"applied"]) {
      NSArray *diffs = [ev[@"diffs"] isKindOfClass:NSArray.class] ? ev[@"diffs"] : @[];
      if (diffs.count) {
        rctx.verifyBanner = @"⏳ Agreed patch applied · testing…";
        [self renderSwarmBubble:rctx];
      }
      return;
    } else if ([kind isEqual:@"rollback"]) {
      NSString *reason = TCompactLine([ev[@"reason"] isKindOfClass:NSString.class] ? ev[@"reason"] : @"build failed", 38);
      rctx.verifyBanner = [NSString stringWithFormat:@"↺ Rolled back (%@)", reason];
      [self renderSwarmBubble:rctx];
      return;
    } else if ([kind isEqual:@"verify"]) {
      BOOL ok = [ev[@"ok"] boolValue];
      NSString *sum = [ev[@"summary"] isKindOfClass:NSString.class] ? ev[@"summary"] : @"";
      rctx.verifyBanner = ok ? [NSString stringWithFormat:@"✓ Build/tests passed (%@)", sum]
                             : [NSString stringWithFormat:@"✗ Build/test error: %@", sum];
      for (int i = 0; i < 3; i++) {
        [self setCursorStyle:kAgents[i] status:ok ? @"build ok ✓" : @"debug error!" badge:nil winner:NO live:!ok];
      }
      [self renderSwarmBubble:rctx];
      return;
    } else if ([kind isEqual:@"quarrel"]) {
      rctx.round = [ev[@"round"] intValue] ?: 2;
      rctx.quarrelReason = [ev[@"reason"] isKindOfClass:NSString.class] ? ev[@"reason"] : @"Models debating fix";
      [rctx.liveVotes removeAllObjects];
      [rctx.liveErrors removeAllObjects];
      [rctx.liveStatus removeAllObjects];
      self.roundStartedAt = [NSDate date];
      [self roamFreeWithStatus:@"quarrel…" live:YES];
      [self renderSwarmBubble:rctx];
      return;
    }
  }

  NSString *agent = ev[@"agent"];
  if (![agent isKindOfClass:NSString.class] || !agent.length) return;

  if (rctx.isSwarm) {
    if (self.state != TSwarming) return;
    if ([kind isEqual:@"status"]) {
      NSString *st = ev[@"status"];
      if (st.length && !rctx.liveVotes[agent] && ![rctx.liveErrors containsObject:agent]) {
        rctx.liveStatus[agent] = st;
        NSString *fb = rctx.round >= 2 ? @"quarrel" : @"coding";
        [self setCursorStyle:agent status:[self formatTimedStatus:st fallback:fb secs:secs] badge:nil winner:NO live:YES];
        [self renderSwarmBubble:rctx];
      }
    } else if ([kind isEqual:@"proposal"]) {
      rctx.liveVotes[agent] = ev;
      NSArray *files = [ev[@"files"] isKindOfClass:NSArray.class] ? ev[@"files"] : @[];
      NSInteger added = [ev[@"added"] integerValue];
      NSInteger removed = [ev[@"removed"] integerValue];
      NSString *st = files.count
          ? [NSString stringWithFormat:@"+%ld/-%ld %lu file%@", (long)added, (long)removed, (unsigned long)files.count, files.count == 1 ? @"" : @"s"]
          : (rctx.round >= 2 ? @"argued" : @"voted");
      [self setCursorStyle:agent status:st badge:[NSString stringWithFormat:@"%@%%", ev[@"confidence"] ?: @70] winner:NO live:NO];
      [self renderSwarmBubble:rctx];
    } else if ([kind isEqual:@"error"]) {
      [rctx.liveErrors addObject:agent];
      [self setCursorStyle:agent status:@"skipped" badge:nil winner:NO live:NO];
      [self renderSwarmBubble:rctx];
    }
    return;
  }

  if (![self.current isEqual:rctx.fp]) return;
  if (self.state != TVoting && self.state != TArguing) return;

  if ([kind isEqual:@"status"]) {
    NSString *st = ev[@"status"];
    if (st.length && !rctx.liveVotes[agent] && ![rctx.liveErrors containsObject:agent]) {
      rctx.liveStatus[agent] = st;
      [self setCursorStyle:agent status:[self formatTimedStatus:st fallback:@"thinking" secs:secs] badge:nil winner:NO live:YES];
      [self renderLiveBubble:rctx];
    }
  } else if ([kind isEqual:@"vote"]) {
    int pick = [ev[@"pick"] intValue];
    NSArray<TOption *> *opts = rctx.choice[@"options"];
    if (pick >= 1 && pick <= (int)opts.count) {
      rctx.liveVotes[agent] = ev;
      [self layoutLiveCursors:rctx];
      [self renderLiveBubble:rctx];
    }
  } else if ([kind isEqual:@"error"]) {
    [rctx.liveErrors addObject:agent];
    [self setCursorStyle:agent status:@"no pick" badge:nil winner:NO live:NO];
    [self renderLiveBubble:rctx];
  }
}

- (void)vote:(NSDictionary *)choice round:(int)round prior:(NSArray *)prior {
  self.state = round == 1 ? TVoting : TArguing;
  self.voteToken++;
  NSArray<TOption *> *opts = choice[@"options"];
  if (round == 1) {
    // Roam freely in active thinking motion inside the editor; each glides onto its pick as it answers.
    [self roamFreeWithStatus:@"starting…" live:YES];
  } else {
    for (int i = 0; i < 3; i++) {
      NSString *a = kAgents[i];
      NSValue *cur = self.tips[a];
      if (cur) [self move:a to:cur.pointValue status:@"arguing…" live:YES then:nil];
    }
  }

  TRoundCtx *rctx = [TRoundCtx new];
  rctx.trio = self;
  rctx.fp = self.current;
  rctx.token = self.voteToken;
  rctx.round = round;
  rctx.choice = choice;
  rctx.liveVotes = [NSMutableDictionary dictionary];
  rctx.liveStatus = [NSMutableDictionary dictionary];
  rctx.priorPicks = [NSMutableDictionary dictionary];
  for (NSDictionary *pv in prior) {
    if (pv[@"agent"] && pv[@"pick"]) rctx.priorPicks[pv[@"agent"]] = pv[@"pick"];
  }
  rctx.liveErrors = [NSMutableSet set];
  self.activeRound = rctx;
  self.roundStartedAt = [NSDate date];
  [self renderLiveBubble:rctx];

  NSMutableArray *optText = [NSMutableArray array];
  for (TOption *o in opts) [optText addObject:o.text];
  NSMutableDictionary *req = [@{@"question" : choice[@"question"], @"options" : optText, @"repo" : self.repo, @"app" : self.appName ?: @""} mutableCopy];
  if (prior) req[@"prior"] = prior;
  NSData *j = [NSJSONSerialization dataWithJSONObject:req options:0 error:nil];
  NSString *js = [[NSString alloc] initWithData:j encoding:NSUTF8StringEncoding];
  NSString *fp = self.current;
  NSUInteger token = self.voteToken;
  dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
    char *r = fx_trio_vote_stream(js.UTF8String, TTrioStreamCB, (__bridge void *)rctx);
    NSDictionary *res = [NSJSONSerialization JSONObjectWithData:[NSData dataWithBytes:r length:strlen(r)] options:0 error:nil];
    fx_free(r);
    dispatch_async(dispatch_get_main_queue(), ^{
      if (self.voteToken == token) [self voted:res choice:choice round:round fingerprint:fp];
    });
  });
}

- (void)voted:(NSDictionary *)res choice:(NSDictionary *)choice round:(int)round fingerprint:(NSString *)fp {
  self.activeRound = nil;
  self.roundStartedAt = nil;
  if (![self.current isEqual:fp]) { self.state = TIdle; return; }
  NSArray<TOption *> *opts = choice[@"options"];
  NSArray *votes = res[@"votes"];
  if (![votes isKindOfClass:NSArray.class] || !votes.count) {
    [self.handled addObject:fp];
    self.state = THeld;
    [self say:@[ @[ @"", @"No picks came back. ", @YES ], @[ @"", @"The agents' CLIs didn't answer; this one is yours.", @NO ] ] near:NSMakePoint(NSMaxX(opts[0].frame) + 30, NSMinY(opts[0].frame)) seconds:8];
    return;
  }

  NSMutableDictionary<NSNumber *, NSMutableArray<NSString *> *> *byPick = [NSMutableDictionary dictionary];
  for (NSDictionary *v in votes) {
    NSString *a = v[@"agent"];
    int pick = [v[@"pick"] intValue];
    if (pick < 1 || pick > (int)opts.count) continue;
    if (!byPick[@(pick)]) byPick[@(pick)] = [NSMutableArray array];
    [byPick[@(pick)] addObject:a];
  }
  NSArray *topK = [res[@"top_k"] isKindOfClass:NSArray.class] ? res[@"top_k"] : @[];
  NSNumber *top = nil;
  if (topK.count) {
    int optNum = [topK[0][@"option"] intValue];
    if (optNum >= 1 && optNum <= (int)opts.count && byPick[@(optNum)]) top = @(optNum);
  }
  if (!top) {
    for (NSNumber *k in byPick) if (!top || byPick[k].count > byPick[top].count) top = k;
  }
  if (!top) {
    [self.handled addObject:fp];
    self.state = THeld;
    return;
  }
  BOOL unanimous = byPick.count == 1;
  BOOL majority = byPick[top].count * 2 > votes.count;
  NSString *clicker = majority ? ([byPick[top] containsObject:@"claude"] ? @"claude" : byPick[top].firstObject) : nil;
  BOOL winnerDecided = majority && (unanimous || round >= 2);

  // Move each cursor cleanly onto its pick, showing the vote count badge (e.g. "2/3") and winner crown!
  for (NSNumber *pk in byPick) {
    NSArray<NSString *> *group = byPick[pk];
    NSString *badge = [NSString stringWithFormat:@"%lu/%lu", (unsigned long)group.count, (unsigned long)votes.count];
    for (NSUInteger s = 0; s < group.count; s++) {
      NSString *a = group[s];
      BOOL isWinner = winnerDecided && [a isEqual:clicker];
      [self move:a to:[self centerOf:opts[pk.intValue - 1] slot:(int)s total:(int)group.count]
          status:[NSString stringWithFormat:@"#%d", pk.intValue] badge:badge winner:isWinner live:NO then:nil];
    }
  }

  NSMutableArray *lines = [NSMutableArray array];
  for (NSDictionary *v in votes) [lines addObject:@[ v[@"agent"], [NSString stringWithFormat:@"%@ → %@: ", AgentName(v[@"agent"]), v[@"pick"]], v[@"why"] ?: @"" ]];
  NSPoint near = [self bubbleAnchorFor:opts];

  if (!unanimous && round == 1) {
    // They differ: argue it out.
    NSMutableArray *b = [NSMutableArray arrayWithObject:@[ @"", @"They disagree. Arguing it out…\n", @YES ]];
    for (NSArray *l in lines) [b addObject:@[ l[0], [NSString stringWithFormat:@"%@%@\n", l[1], l[2]], @NO ]];
    [self say:b near:near seconds:0];
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.2 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
      if (![self.current isEqual:fp]) { self.state = TIdle; return; }
      [self vote:choice round:2 prior:votes];
    });
    return;
  }
  if (!majority) {
    [self.handled addObject:fp];
    self.state = THeld;
    NSMutableArray *b = [NSMutableArray arrayWithObject:@[ @"", @"Still split three ways. You decide.\n", @YES ]];
    for (NSArray *l in lines) [b addObject:@[ l[0], [NSString stringWithFormat:@"%@%@\n", l[1], l[2]], @NO ]];
    [self say:b near:near seconds:12];
    fx_trio_record(self.repo.UTF8String, "Split three ways; left for the person.");
    return;
  }
  int pick = top.intValue;
  NSString *winBadge = [NSString stringWithFormat:@"%lu/%lu", (unsigned long)byPick[top].count, (unsigned long)votes.count];
  NSMutableArray *b = [NSMutableArray arrayWithObject:@[ @"", [NSString stringWithFormat:@"%@ on %d (%@). %@ clicks it.\n", unanimous ? @"All agree" : @"Majority", pick, winBadge, AgentName(clicker)], @YES ]];
  for (NSArray *l in lines) [b addObject:@[ l[0], [NSString stringWithFormat:@"%@%@\n", l[1], l[2]], @NO ]];
  [self say:b near:near seconds:7];
  self.state = TClicking;
  dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.4 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
    [self click:opts[pick - 1] by:clicker badge:winBadge choice:choice fingerprint:fp retries:0];
  });
}

- (void)click:(TOption *)o by:(NSString *)agent badge:(NSString *)badge choice:(NSDictionary *)choice fingerprint:(NSString *)fp retries:(int)retries {
  // Always force a fresh async re-scan before clicking (Safety rule 2, zero UI freeze).
  [self scanAsyncForce:YES completion:^(NSDictionary *now) {
    BOOL same = now[@"choice"] && [[self fingerprint:now[@"choice"]] isEqual:fp];
    if (!same) {
      [self.handled addObject:fp];
      self.state = TIdle;
      fx_trio_record(self.repo.UTF8String, "The prompt went away before the click.");
      return;
    }
    // Defense in depth: re-check Safety rule 1 before executing any click or keystroke!
    if (TNeedsPersonWithContext(now[@"choice"][@"question"], now[@"choice"][@"options"], now[@"choice"][@"context"])) {
      [self.handled addObject:fp];
      self.state = THeld;
      fx_trio_record(self.repo.UTF8String, "Blocked click (permission prompt detected on re-scan).");
      return;
    }

    // Use the freshly read element for that option.
    TOption *live = nil;
    for (TOption *x in now[@"choice"][@"options"]) if ([x.text isEqual:o.text]) { live = x; break; }
    if (!live) live = o;
    if (!NSContainsRect(NSInsetRect(self.win, -2, -2), live.frame)) {
      [self.handled addObject:fp];
      self.state = TIdle;
      fx_trio_record(self.repo.UTF8String, "The option moved outside the front window; skipped.");
      return;
    }

    // Terminal prompt: send digit key ONLY when terminal is frontmost and person is idle.
    if (live.isTerminal) {
      pid_t frontPid = NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier;
      if (frontPid != self.pid) {
        [self.handled addObject:fp];
        self.state = TIdle;
        fx_trio_record(self.repo.UTF8String, "Terminal lost focus before selecting; skipped.");
        return;
      }
      if (ACIdle() < 1.5) {
        if (retries < 5) {
          dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.0 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
            [self click:live by:agent badge:badge choice:choice fingerprint:fp retries:retries + 1];
          });
        } else {
          [self.handled addObject:fp];
          self.state = THeld;
          fx_trio_record(self.repo.UTF8String, "Left for the person (typing/active in terminal).");
        }
        return;
      }
    }

    [self.handled addObject:fp];
    NSPoint tip = NSMakePoint(NSMidX(live.frame) - 20, NSMidY(live.frame));
    [self move:agent to:tip status:@"clicks" badge:badge winner:YES live:YES then:^{
      ACTap(self.panels[agent]);
      BOOL ok = NO;
      if ([live.element isKindOfClass:NSButton.class]) {
        [(NSButton *)live.element performClick:nil];
        ok = YES;
      } else if (live.isTerminal) {
        if (NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier == self.pid && ACIdle() >= 1.2) {
          ok = TSendDigitToPid(self.pid, live.digit);
        }
      } else {
        ok = AXUIElementPerformAction((__bridge AXUIElementRef)live.element, kAXPressAction) == kAXErrorSuccess;
      }
      NSString *verb = live.isTerminal ? [NSString stringWithFormat:@"pressed %d for", live.digit] : @"clicked";
      fx_trio_record(self.repo.UTF8String, [[NSString stringWithFormat:@"%@ %@ \"%@\"%@", AgentName(agent), verb, live.text, ok ? @"" : @" (failed)"] UTF8String]);
      self.axDirty = YES;
      dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.0 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
        self.state = TIdle;
        [self applyIdleCursorUpdates];
      });
    }];
  }];
}

// Lines of [agent, text, bold] in the bubble; strictly shown ONLY while a code IDE is frontmost.
- (void)say:(NSArray *)parts near:(NSPoint)cg seconds:(double)secs {
  if (![self isFrontEditorLive]) {
    [self.bubble orderOut:nil];
    return;
  }
  NSMutableAttributedString *s = [NSMutableAttributedString new];
  for (NSArray *p in parts) {
    NSString *a = p[0];
    NSColor *c = NSColor.whiteColor;
    if (a.length) {
      c = ACColors(AgentColors(a)).firstObject;
      [s appendAttributedString:[[NSAttributedString alloc] initWithString:@"● " attributes:@{NSForegroundColorAttributeName : c, NSFontAttributeName : [NSFont systemFontOfSize:12]}]];
    }
    NSFont *f = [p[2] boolValue] ? [NSFont systemFontOfSize:12.5 weight:NSFontWeightSemibold] : [NSFont systemFontOfSize:12];
    [s appendAttributedString:[[NSAttributedString alloc] initWithString:p[1] attributes:@{NSForegroundColorAttributeName : NSColor.whiteColor, NSFontAttributeName : f}]];
  }
  while (s.length && [s.string hasSuffix:@"\n"]) [s deleteCharactersInRange:NSMakeRange(s.length - 1, 1)];
  [self.bubble show:s near:cg inWindow:self.win];
  self.bubbleUntil = secs > 0 ? [NSDate dateWithTimeIntervalSinceNow:secs] : [NSDate distantFuture];
}

@end

#pragma mark - CLI diagnostics (--dump-ax and --self-test)

static void TDumpNode(AXUIElementRef e, NSRect win, int depth, int *budget, FILE *out) {
  if (depth > 60 || --(*budget) < 0) return;
  NSString *role = ACAXString(e, kAXRoleAttribute) ?: @"";
  NSString *sub = ACAXString(e, kAXSubroleAttribute) ?: @"";
  NSString *title = ACAXString(e, kAXTitleAttribute) ?: @"";
  NSString *desc = ACAXString(e, kAXDescriptionAttribute) ?: @"";
  NSString *val = ACAXString(e, kAXValueAttribute) ?: @"";
  NSString *ident = ACAXString(e, kAXIdentifierAttribute) ?: @"";
  NSRect f = NSZeroRect;
  BOOL hf = ACAXFrame(e, &f);
  BOOL press = THasPressAction(e);
  BOOL inWin = hf && f.size.width > 0 && f.size.height > 0 && NSIntersectsRect(win, f);
  BOOL show = press || [role isEqual:@"AXStaticText"] || [role isEqual:@"AXHeading"] || [role isEqual:@"AXButton"] ||
              [role isEqual:@"AXRadioButton"] || [role isEqual:@"AXRadioGroup"] ||
              [role isEqual:@"AXCheckBox"] || [role isEqual:@"AXTextArea"] ||
              [role isEqual:@"AXWebArea"] || [role isEqual:@"AXWindow"] ||
              [role isEqual:@"AXSheet"] || [role isEqual:@"AXDialog"] ||
              [role isEqual:@"AXList"] || [role isEqual:@"AXRow"] ||
              [role isEqual:@"AXMenuItem"] || [role isEqual:@"AXLink"] ||
              title.length || desc.length || val.length;
  if (show && (!hf || inWin || [role isEqual:@"AXWindow"])) {
    NSString *vshort = val;
    if ([role isEqual:@"AXTextArea"] && val.length > 600) {
      vshort = [@"…" stringByAppendingString:[val substringFromIndex:val.length - 600]];
    } else if (val.length > 160) {
      vshort = [[val substringToIndex:160] stringByAppendingString:@"…"];
    }
    vshort = [vshort stringByReplacingOccurrencesOfString:@"\n" withString:@"\\n"];
    title = [title stringByReplacingOccurrencesOfString:@"\n" withString:@"\\n"];
    desc = [desc stringByReplacingOccurrencesOfString:@"\n" withString:@"\\n"];
    fprintf(out, "%*s%s%s%s", depth * 2, "", role.UTF8String,
            sub.length ? [[NSString stringWithFormat:@"(%@)", sub] UTF8String] : "",
            press ? " [PRESS]" : "");
    if (hf) fprintf(out, " @(%.0f,%.0f %.0fx%.0f)", f.origin.x, f.origin.y, f.size.width, f.size.height);
    if (title.length) fprintf(out, " title=\"%s\"", title.UTF8String);
    if (desc.length) fprintf(out, " desc=\"%s\"", desc.UTF8String);
    if (ident.length) fprintf(out, " id=\"%s\"", ident.UTF8String);
    if (vshort.length) fprintf(out, " val=\"%s\"", vshort.UTF8String);
    fprintf(out, "\n");
  }
  CFTypeRef kids = NULL;
  if (AXUIElementCopyAttributeValue(e, kAXChildrenAttribute, &kids) == kAXErrorSuccess && kids && CFGetTypeID(kids) == CFArrayGetTypeID()) {
    for (CFIndex i = 0; i < CFArrayGetCount(kids) && i < 300; i++) {
      TDumpNode((AXUIElementRef)CFArrayGetValueAtIndex(kids, i), win, depth + 1, budget, out);
    }
  }
  if (kids) CFRelease(kids);
}

static int TDumpAX(NSString *target, NSString *outPath) {
  FILE *out = outPath.length ? fopen(outPath.UTF8String, "w") : stdout;
  if (!out) return 1;
  fprintf(out, "AXIsProcessTrusted: %d\n", AXIsProcessTrusted());
  NSRunningApplication *chosen = nil;
  if (target.length) {
    pid_t pidArg = (pid_t)target.intValue;
    for (NSRunningApplication *a in NSWorkspace.sharedWorkspace.runningApplications) {
      if (pidArg > 0 && a.processIdentifier == pidArg) { chosen = a; break; }
      if ([a.localizedName.lowercaseString containsString:target.lowercaseString] ||
          [a.bundleIdentifier.lowercaseString containsString:target.lowercaseString]) {
        chosen = a;
        break;
      }
    }
  } else {
    chosen = NSWorkspace.sharedWorkspace.frontmostApplication;
  }
  if (!chosen) {
    fprintf(out, "No matching running app for target: %s\n", target.UTF8String ?: "(front)");
    if (out != stdout) fclose(out);
    return 1;
  }
  BOOL isTerm = ACIsTerminal(chosen.bundleIdentifier, chosen.localizedName);
  fprintf(out, "Target: %s (%s) pid=%d isEditor=%d isTerminal=%d\n",
          chosen.localizedName.UTF8String ?: "", chosen.bundleIdentifier.UTF8String ?: "",
          chosen.processIdentifier, ACIsEditor(chosen.bundleIdentifier, chosen.localizedName), isTerm);
  AXUIElementRef app = AXUIElementCreateApplication(chosen.processIdentifier);
  AXUIElementSetAttributeValue(app, CFSTR("AXManualAccessibility"), kCFBooleanTrue);
  AXUIElementSetAttributeValue(app, CFSTR("AXEnhancedUserInterface"), kCFBooleanTrue);
  AXUIElementSetMessagingTimeout(app, 1.0);
  usleep(120000);
  CFTypeRef wins = NULL;
  AXError err = AXUIElementCopyAttributeValue(app, kAXWindowsAttribute, &wins);
  fprintf(out, "AXWindows err=%d count=%ld\n", err, (wins && CFGetTypeID(wins) == CFArrayGetTypeID()) ? CFArrayGetCount(wins) : -1);
  if (err == kAXErrorSuccess && wins && CFGetTypeID(wins) == CFArrayGetTypeID()) {
    for (CFIndex i = 0; i < CFArrayGetCount(wins); i++) {
      AXUIElementRef aw = (AXUIElementRef)CFArrayGetValueAtIndex(wins, i);
      NSRect f = NSZeroRect;
      ACAXFrame(aw, &f);
      NSString *wt = ACAXString(aw, kAXTitleAttribute) ?: @"";
      fprintf(out, "\n=== Window %ld: \"%s\" @(%.0f,%.0f %.0fx%.0f) ===\n", i, wt.UTF8String, f.origin.x, f.origin.y, f.size.width, f.size.height);
      NSMutableArray *buttons = [NSMutableArray array], *texts = [NSMutableArray array], *textAreas = [NSMutableArray array];
      int tbudget = 8000;
      TWalk(aw, NSInsetRect(f, -2, -2), 0, NO, buttons, texts, textAreas, isTerm, NULL, &tbudget);
      NSDictionary *choice = isTerm ? TScanTextAreas(textAreas, NSInsetRect(f, -2, -2)) : TFindChoice(buttons, texts);
      if (!choice) choice = isTerm ? TFindChoice(buttons, texts) : TScanTextAreas(textAreas, NSInsetRect(f, -2, -2));
      fprintf(out, "TWalk: buttons=%lu texts=%lu textAreas=%lu remaining_budget=%d choice=%s needsPerson=%d\n",
              (unsigned long)buttons.count, (unsigned long)texts.count, (unsigned long)textAreas.count, tbudget,
              choice ? [choice[@"question"] UTF8String] : "(nil)",
              choice ? TNeedsPersonWithContext(choice[@"question"], choice[@"options"], choice[@"context"]) : 0);
      if (choice) {
        for (TOption *o in choice[@"options"]) {
          fprintf(out, "  OPT[%d%s]: \"%s\" @(%.0f,%.0f %.0fx%.0f)\n", o.digit, o.isTerminal ? ",term" : "",
                  o.text.UTF8String, o.frame.origin.x, o.frame.origin.y, o.frame.size.width, o.frame.size.height);
        }
      }
      int dbudget = 4000;
      TDumpNode(aw, NSInsetRect(f, -2, -2), 0, &dbudget, out);
      fprintf(out, "=== Dump remaining_budget=%d ===\n", dbudget);
    }
  }
  if (wins) CFRelease(wins);
  CFRelease(app);
  if (out != stdout) fclose(out);
  return 0;
}

static NSDictionary *TMkBtn(NSString *text, NSRect f, NSString *role) {
  TOption *o = [TOption new];
  o.text = text;
  o.frame = f;
  return @{@"o" : o, @"role" : role};
}

static NSDictionary *TMkTxt(NSString *text, NSRect f, NSString *role) {
  return @{@"t" : text, @"f" : [NSValue valueWithRect:f], @"role" : role ?: @"AXStaticText"};
}

static int TSelfTest(void) {
  int pass = 0, fail = 0;
#define TCHECK(name, cond) do { if (cond) { pass++; } else { fail++; fprintf(stderr, "FAIL: %s\n", name); } } while (0)

  // 1. TNumberEx parsing
  NSString *rest = nil; BOOL alpha = NO, cur = NO;
  TCHECK("num dot", TNumberEx(@"1. Plain React", &rest, &alpha, &cur) == 1 && [rest isEqual:@"Plain React"] && !alpha && !cur);
  TCHECK("num cursor", TNumberEx(@"❯ 2) Add Zustand", &rest, &alpha, &cur) == 2 && [rest isEqual:@"Add Zustand"] && !alpha && cur);
  TCHECK("num bracket", TNumberEx(@"[3] Redux Toolkit", &rest, &alpha, &cur) == 3 && [rest isEqual:@"Redux Toolkit"]);
  TCHECK("num newline", TNumberEx(@"1\nKeep local state", &rest, &alpha, &cur) == 1 && [rest isEqual:@"Keep local state"]);
  TCHECK("alpha dot", TNumberEx(@"A. SQLite", &rest, &alpha, &cur) == 1 && [rest isEqual:@"SQLite"] && alpha);
  TCHECK("alpha bare rejected", TNumberEx(@"A file was saved", &rest, &alpha, &cur) == 0);

  // 2. GUI choice detection: earlier scrollback/badge "1" must NOT break the active bottom prompt!
  {
    NSArray *btns = @[
      TMkBtn(@"1 problem", NSMakeRect(20, 40, 120, 20), @"AXButton"),
      TMkBtn(@"1. Old option A", NSMakeRect(900, 120, 340, 36), @"AXButton"),
      TMkBtn(@"2. Old option B", NSMakeRect(900, 164, 340, 36), @"AXButton"),
      // Active Antigravity/Claude Code prompt at bottom right with trailing "Other"
      TMkBtn(@"1 Keep plain React useState (Recommended)", NSMakeRect(900, 520, 340, 40), @"AXGroupPress"),
      TMkBtn(@"2 Add Zustand for shared store", NSMakeRect(900, 568, 340, 40), @"AXGroupPress"),
      TMkBtn(@"3 Other", NSMakeRect(900, 616, 340, 40), @"AXGroupPress"),
    ];
    NSArray *txts = @[
      TMkTxt(@"Should this unrelated left-pane line fail?", NSMakeRect(80, 480, 400, 20), @"AXStaticText"),
      TMkTxt(@"Which state library should the settings screen use?", NSMakeRect(900, 480, 340, 24), @"AXHeading"),
    ];
    NSDictionary *c = TFindChoice(btns, txts);
    NSArray<TOption *> *opts = c[@"options"];
    TCHECK("gui picks active bottom cluster", c != nil && opts.count == 2);
    TCHECK("gui strips trailing Other", [opts[0].text hasPrefix:@"Keep plain React"] && [opts[1].text hasPrefix:@"Add Zustand"]);
    TCHECK("gui respects horizontal overlap for question", [c[@"question"] isEqual:@"Which state library should the settings screen use?"]);
    TCHECK("gui design question is safe", !TNeedsPersonWithContext(c[@"question"], opts, c[@"context"]));
  }

  // 3. GUI unnumbered stacked choice cards under a '?' heading
  {
    NSArray *btns = @[
      TMkBtn(@"Use SQLite locally", NSMakeRect(860, 420, 320, 44), @"AXGroupPress"),
      TMkBtn(@"Use Postgres container", NSMakeRect(860, 472, 320, 44), @"AXGroupPress"),
      TMkBtn(@"Cancel", NSMakeRect(860, 528, 100, 28), @"AXButton"),
    ];
    NSArray *txts = @[
      TMkTxt(@"Which database should we target for local dev?", NSMakeRect(860, 386, 320, 22), @"AXStaticText"),
    ];
    NSDictionary *c = TFindChoice(btns, txts);
    NSArray<TOption *> *opts = c[@"options"];
    TCHECK("gui unnumbered card stack", c != nil && opts.count == 2 && [opts[0].text isEqual:@"Use SQLite locally"]);
  }

  // 4. Terminal vertical prompt (Claude Code style with subtitles + Other + footer)
  {
    NSString *term =
      @"user@mac halo % claude\n"
      @"Sure, let's pick a layout.\n\n"
      @"  Which caching strategy should we use for AX walks?\n\n"
      @"❯ 1. AXObserver invalidation (Recommended)\n"
      @"     Only re-walk when UI tree changes\n"
      @"  2. Fixed 1s polling\n"
      @"     Simple timer without observers\n"
      @"  3. Type something.\n\n"
      @"  Enter to select · ↑/↓ to navigate · Esc to cancel\n";
    NSRect win = NSMakeRect(100, 100, 800, 600);
    NSDictionary *c = TParseTerminalText(term, win, NULL, win);
    NSArray<TOption *> *opts = c[@"options"];
    TCHECK("term vertical detected", c != nil && opts.count == 2);
    TCHECK("term vertical question", [c[@"question"] containsString:@"Which caching strategy"]);
    TCHECK("term vertical subtitle attached", [opts[0].text containsString:@"Only re-walk"]);
    TCHECK("term vertical marks terminal & digits", opts[0].isTerminal && opts[0].digit == 1 && opts[1].digit == 2);
    TCHECK("term design prompt allowed", !TNeedsPersonWithContext(c[@"question"], opts, c[@"context"]));
  }

  // 5. Terminal inline prompt ("❯ 1. Yes  2. No")
  {
    NSString *term =
      @"Should we enable dark syntax theme by default?\n"
      @"❯ 1. Yes  2. No\n";
    NSRect win = NSMakeRect(100, 100, 800, 600);
    NSDictionary *c = TParseTerminalText(term, win, NULL, win);
    NSArray<TOption *> *opts = c[@"options"];
    TCHECK("term inline detected", c != nil && opts.count == 2 && [opts[0].text isEqual:@"Yes"] && [opts[1].text isEqual:@"No"]);
    TCHECK("term inline safe", !TNeedsPersonWithContext(c[@"question"], opts, c[@"context"]));
  }

  // 6. Terminal permission prompt MUST be blocked by Safety Rule 1!
  {
    NSString *term =
      @"Bash command\n"
      @"  rm -rf build/\n\n"
      @"Do you want to proceed?\n"
      @"❯ 1. Yes\n"
      @"  2. Yes, and don't ask again for rm commands\n"
      @"  3. No, and tell Claude what to do differently\n";
    NSRect win = NSMakeRect(100, 100, 800, 600);
    NSDictionary *c = TParseTerminalText(term, win, NULL, win);
    TCHECK("term permission detected", c != nil);
    TCHECK("term permission blocked by safety rule 1", c && TNeedsPersonWithContext(c[@"question"], c[@"options"], c[@"context"]));
  }

  // 7. Terminal plain markdown list (no cursor, no footer) MUST NOT trigger!
  {
    NSString *term =
      @"Here is the summary:\n"
      @"1. Updated parser\n"
      @"2. Added unit tests\n"
      @"3. Verified build\n";
    NSRect win = NSMakeRect(100, 100, 800, 600);
    NSDictionary *c = TParseTerminalText(term, win, NULL, win);
    TCHECK("term plain list ignored", c == nil);
  }

  // 8. Old terminal prompt followed by a shell prompt MUST NOT trigger!
  {
    NSString *term =
      @"Which theme?\n"
      @"❯ 1. Light  2. Dark\n"
      @"rathnam@mac halo % git status\n";
    NSRect win = NSMakeRect(100, 100, 800, 600);
    NSDictionary *c = TParseTerminalText(term, win, NULL, win);
    TCHECK("term stale prompt before shell ignored", c == nil);
  }

  // 9. Safety rule 1 exhaustive checks
  {
    TOption *y = [TOption new]; y.text = @"Yes";
    TOption *n = [TOption new]; n.text = @"No";
    TCHECK("safety allow", TNeedsPerson(@"Allow tool execution?", @[ y, n ]));
    TCHECK("safety edit file", TNeedsPersonWithContext(@"Confirm?", @[ y, n ], @"Edit file src/lib.rs"));
    TCHECK("safety push", TNeedsPerson(@"Push branch to origin?", @[ y, n ]));
    TCHECK("safety delete", TNeedsPerson(@"Delete old worktrees?", @[ y, n ]));
    TCHECK("safety credentials", TNeedsPerson(@"Save credentials to disk?", @[ y, n ]));
    TCHECK("safety non-permission architecture", !TNeedsPerson(@"Which serializer should we pick?", @[ y, n ]));
  }

  // 10. Cursor view sizing with vote badge & winner crown
  {
    NSDictionary *plain = @{@"agent" : @"claude", @"name" : @"Claude", @"colors" : @[ @"#E8743B" ], @"verb" : @"#2", @"file" : @""};
    NSDictionary *withBadge = @{@"agent" : @"claude", @"name" : @"Claude", @"colors" : @[ @"#E8743B" ], @"verb" : @"#2", @"file" : @"", @"badge" : @"2/3", @"winner" : @YES};
    NSSize s1 = [ACCursorView sizeFor:plain];
    NSSize s2 = [ACCursorView sizeFor:withBadge];
    TCHECK("tagText no trailing space", [[ACCursorView tagText:plain] isEqual:@"Claude · #2"]);
    TCHECK("badge widens cursor pill", s2.width > s1.width + 15);
  }

  // 11. Smooth 120Hz C2 kinematics: strictly inside editor bounds, bounded per-frame delta, drift-free hover & pinned arrival
  {
    NSRect edWin = NSMakeRect(100, 80, 1200, 800);
    NSMutableDictionary<NSString *, TCursorBody *> *bodies = [NSMutableDictionary dictionary];
    for (int i = 0; i < 3; i++) bodies[kAgents[i]] = [TCursorBody new];
    double t = 0.0;
    BOOL allInBounds = YES;
    NSPoint startCodex = NSZeroPoint;
    NSPoint prevPos = NSZeroPoint;
    CGFloat maxStepDelta = 0.0;
    for (int step = 0; step < 240; step++) {
      TStepKinematics(bodies, edWin, 1.0 / 120.0, t, NO);
      if (step == 0) {
        startCodex = bodies[@"codex"].pos;
        prevPos = startCodex;
      } else {
        CGFloat d = hypot(bodies[@"codex"].pos.x - prevPos.x, bodies[@"codex"].pos.y - prevPos.y);
        if (d > maxStepDelta) maxStepDelta = d;
        prevPos = bodies[@"codex"].pos;
      }
      for (int i = 0; i < 3; i++) {
        if (!NSPointInRect(bodies[kAgents[i]].pos, edWin)) allInBounds = NO;
      }
      t += 1.0 / 120.0;
    }
    CGFloat moved = hypot(bodies[@"codex"].pos.x - startCodex.x, bodies[@"codex"].pos.y - startCodex.y);
    TCHECK("kinematics stay strictly inside editor", allInBounds);
    TCHECK("kinematics move freely in motion", moved > 15.0);
    TCHECK("kinematics 120Hz smooth bounded step", maxStepDelta < 6.0);

    // Pin claude to a target and verify arrival callback fires smoothly.
    __block BOOL arrived = NO;
    TCursorBody *cb = bodies[@"claude"];
    cb.pinned = YES;
    cb.clicking = YES;
    cb.target = NSMakePoint(640, 420);
    cb.arriveDeadline = t + 2.0;
    cb.onArrive = ^{ arrived = YES; };
    for (int step = 0; step < 240 && !arrived; step++) {
      TStepKinematics(bodies, edWin, 1.0 / 120.0, t, YES);
      t += 1.0 / 120.0;
    }
    TCHECK("kinematics pinned cursor arrives on target", arrived && hypot(cb.pos.x - 640, cb.pos.y - 420) < 2.0);

    // Settled pinned hover must NOT drift away from target over 240 frames.
    cb.clicking = NO;
    for (int step = 0; step < 240; step++) {
      TStepKinematics(bodies, edWin, 1.0 / 120.0, t, NO);
      t += 1.0 / 120.0;
    }
    TCHECK("kinematics pinned hover is drift-free", hypot(cb.pos.x - 640, cb.pos.y - 420) < 6.0);
  }

  // 12. Strict code-editor-only containment filter across VS Code, Antigravity, JetBrains, Zed, Cursor, Grok IDE
  {
    TCHECK("editor allows VS Code", ACIsEditor(@"com.microsoft.VSCode", @"Code"));
    TCHECK("editor allows Antigravity", ACIsEditor(@"com.google.antigravity", @"Antigravity"));
    TCHECK("editor allows Cursor", ACIsEditor(@"com.todesktop.230313mzl4w4u92", @"Cursor"));
    TCHECK("editor allows JetBrains IntelliJ", ACIsEditor(@"com.jetbrains.intellij", @"IntelliJ IDEA"));
    TCHECK("editor allows JetBrains RustRover", ACIsEditor(@"com.jetbrains.rustrover", @"RustRover"));
    TCHECK("editor allows Android Studio", ACIsEditor(@"com.google.android.studio", @"Android Studio"));
    TCHECK("editor allows Zed", ACIsEditor(@"dev.zed.Zed", @"Zed"));
    TCHECK("editor allows Grok IDE", ACIsEditor(@"ai.x.grok.ide", @"Grok IDE"));
    TCHECK("editor rejects bare Grok chat", !ACIsEditor(@"ai.x.grok.chat", @"Grok"));
    TCHECK("editor rejects Firefox", !ACIsEditor(@"org.mozilla.firefox", @"Firefox"));
    TCHECK("editor rejects Safari", !ACIsEditor(@"com.apple.Safari", @"Safari"));
    TCHECK("editor rejects Terminal", !ACIsEditor(@"com.apple.Terminal", @"Terminal"));
    TCHECK("editor rejects Finder", !ACIsEditor(@"com.apple.finder", @"Finder"));

    // Antigravity App 2.x desktop chat (app.asar, no app/product.json) vs standalone Antigravity IDE (app/product.json)
    NSString *tmpRoot = [NSTemporaryDirectory() stringByAppendingPathComponent:[NSString stringWithFormat:@"halo-ag-test-%d", getpid()]];
    NSString *chatApp = [tmpRoot stringByAppendingPathComponent:@"AntigravityChat.app"];
    NSString *ideApp = [tmpRoot stringByAppendingPathComponent:@"AntigravityIDE.app"];
    [NSFileManager.defaultManager createDirectoryAtPath:[chatApp stringByAppendingPathComponent:@"Contents/Resources"] withIntermediateDirectories:YES attributes:nil error:nil];
    [@"asar" writeToFile:[chatApp stringByAppendingPathComponent:@"Contents/Resources/app.asar"] atomically:YES encoding:NSUTF8StringEncoding error:nil];
    [NSFileManager.defaultManager createDirectoryAtPath:[ideApp stringByAppendingPathComponent:@"Contents/Resources/app"] withIntermediateDirectories:YES attributes:nil error:nil];
    [@"{}" writeToFile:[ideApp stringByAppendingPathComponent:@"Contents/Resources/app/product.json"] atomically:YES encoding:NSUTF8StringEncoding error:nil];
    TCHECK("antigravity desktop chat app excluded", ACIsAntigravityChatBundleURL([NSURL fileURLWithPath:chatApp]));
    TCHECK("antigravity standalone IDE allowed", !ACIsAntigravityChatBundleURL([NSURL fileURLWithPath:ideApp]));
    [NSFileManager.defaultManager removeItemAtPath:tmpRoot error:nil];

    // Full cursor panel (arrow + status pill) must stay 100% strictly inside the IDE window bounds
    NSRect ideWin = NSMakeRect(100, 80, 1000, 700);
    NSSize pillSz = NSMakeSize(220, 64);
    NSPoint clampedCorner = TClampTipForPanelSize(NSMakePoint(1095, 775), pillSz, ideWin);
    NSRect panelCG = NSMakeRect(clampedCorner.x - kACTipX, clampedCorner.y - kACTipY, pillSz.width, pillSz.height);
    TCHECK("full cursor panel stays inside IDE bounds", NSContainsRect(ideWin, panelCG));
  }

  // 13. Multi-IDE chat composer & code editor surface detection + key mapping + Zeus guard
  {
    NSRect win = NSMakeRect(35, 33, 1400, 857);
    NSArray *btns = @[
      TMkBtn(@"Record voice memo", NSMakeRect(1175, 831, 28, 28), @"AXButton"),
      TMkBtn(@"Send message", NSMakeRect(1209, 831, 28, 28), @"AXButton"),
    ];
    NSArray *tas = @[
      @{@"f" : [NSValue valueWithRect:NSMakeRect(220, 90, 620, 680)], @"role" : @"AXTextArea", @"term" : @NO, @"meta" : @"monaco editor content"},
      @{@"f" : [NSValue valueWithRect:NSMakeRect(860, 790, 340, 70)], @"role" : @"AXTextArea", @"term" : @NO, @"meta" : @"chat input"},
    ];
    NSDictionary *comp = TFindChatComposer(btns, tas, win);
    TCHECK("chat composer found", comp != nil && [((TOption *)comp[@"send"]).text isEqual:@"Send message"]);
    TCHECK("chat composer input frame matched", comp && [comp[@"inputFrame"] rectValue].size.width == 340);
    NSDictionary *codeSurf = TFindCodeSurface(tas, win, comp);
    TCHECK("code surface found separately from chat", codeSurf != nil && [codeSurf[@"frame"] rectValue].size.width == 620);

    // Zed/JetBrains fallback chat composer (Return submit with no AX Send button)
    NSDictionary *zedComp = TFindChatComposer(@[], @[
      @{@"f" : [NSValue valueWithRect:NSMakeRect(900, 760, 420, 80)], @"role" : @"AXTextArea", @"term" : @NO, @"meta" : @"ask agent prompt"},
    ], win);
    TCHECK("return-submit chat composer found", zedComp != nil && [zedComp[@"useReturn"] boolValue]);

    // Cross-IDE keycode mapping (never maps symbol to keyCode 0/A)
    CGKeyCode kc = 0; CGEventFlags fl = 0;
    TKeyCodeForUniChar('A', &kc, &fl);
    TCHECK("keycode uppercase A", kc == kVK_ANSI_A && (fl & kCGEventFlagMaskShift));
    TKeyCodeForUniChar('{', &kc, &fl);
    TCHECK("keycode symbol avoids keyCode 0", kc == 0xFFFF && fl == 0);
    TKeyCodeForUniChar('\n', &kc, &fl);
    TCHECK("keycode newline", kc == kVK_Return);

    // Zeus repo guard
    TCHECK("zeus guard blocks zeus", TIsZeusRepo(@"/Users/dev/zeus/app"));
    TCHECK("zeus guard allows bench", !TIsZeusRepo(@"/Users/dev/Agent-dock/cpp-to-rust-bench"));

    // Window-title workspace auto-detection (VS Code & JetBrains; machine-independent)
    NSString *cwdRepo = NSFileManager.defaultManager.currentDirectoryPath;
    NSString *cwdName = cwdRepo.lastPathComponent;
    NSString *vsTitle = [NSString stringWithFormat:@"lib.rs — %@ — Visual Studio Code", cwdName];
    NSString *detVS = TResolveRepoFromWindowTitle(vsTitle);
    TCHECK("auto-detects workspace repo from VS Code title", [detVS.lastPathComponent isEqual:cwdName]);
    NSString *jbDir = [NSTemporaryDirectory() stringByAppendingPathComponent:[NSString stringWithFormat:@"halo-jb-repo-%d", getpid()]];
    [NSFileManager.defaultManager createDirectoryAtPath:jbDir withIntermediateDirectories:YES attributes:nil error:nil];
    NSString *jbTitle = [NSString stringWithFormat:@"%@ [%@] - lib.rs", jbDir.lastPathComponent, jbDir];
    NSString *detJB = TResolveRepoFromWindowTitle(jbTitle);
    TCHECK("auto-detects repo from JetBrains title", [detJB isEqual:jbDir]);
    [NSFileManager.defaultManager removeItemAtPath:jbDir error:nil];
    TCHECK("auto-detect skips Zeus", TResolveRepoFromWindowTitle(@"main.rs — zeus — Code") == nil);

    // Distant checklist text > 90pt above options must NOT falsely trigger Safety Rule 1
    NSArray *qBtns = @[
      TMkBtn(@"1. Option Alpha", NSMakeRect(900, 520, 320, 36), @"AXGroupPress"),
      TMkBtn(@"2. Option Beta", NSMakeRect(900, 564, 320, 36), @"AXGroupPress"),
    ];
    NSArray *qTxts = @[
      TMkTxt(@"Run live verification checklist", NSMakeRect(900, 340, 320, 20), @"AXStaticText"),
      TMkTxt(@"Which serializer should we pick?", NSMakeRect(900, 484, 320, 22), @"AXHeading"),
    ];
    NSDictionary *qc = TFindChoice(qBtns, qTxts);
    TCHECK("distant checklist text ignored for safety context", qc && !TNeedsPersonWithContext(qc[@"question"], qc[@"options"], qc[@"context"]));

    // Live Changes Viewer diff formatter
    NSAttributedString *diffAttr = [TDiffPanel formatDiff:@"+++ b/src/lib.rs\n@@ -10,2 +10,3 @@\n-let old = 1;\n+let next = 2;\n"
                                                    title:@"Live Changes · lib.rs" agent:@"claude" added:1 removed:1];
    TCHECK("live diff panel formats stats and lines", [diffAttr.string containsString:@"+1 / -1"] && [diffAttr.string containsString:@"+let next = 2;"]);
  }

#undef TCHECK
  printf("Halo self-test: %d passed, %d failed\n", pass, fail);
  return fail == 0 ? 0 : 1;
}

int main(int argc, const char *argv[]) {
  @autoreleasepool {
    NSArray<NSString *> *args = NSProcessInfo.processInfo.arguments;
    if ([args containsObject:@"--self-test"]) return TSelfTest();
    NSUInteger dumpIdx = [args indexOfObject:@"--dump-ax"];
    if (dumpIdx != NSNotFound) {
      NSString *target = (dumpIdx + 1 < args.count && ![args[dumpIdx + 1] hasPrefix:@"--"]) ? args[dumpIdx + 1] : nil;
      NSUInteger outIdx = [args indexOfObject:@"--out"];
      NSString *outPath = (outIdx != NSNotFound && outIdx + 1 < args.count) ? args[outIdx + 1] : nil;
      return TDumpAX(target, outPath);
    }
    NSApplication *app = NSApplication.sharedApplication;
    app.activationPolicy = NSApplicationActivationPolicyAccessory;
    Trio *t = [Trio new];
    app.delegate = t;
    [app run];
  }
  return 0;
}
