# Input

```json
{
  "type": "col",
  "props": {"gap": 1},
  "children": [
    {"type": "bold", "children": ["Standalone bold"]},
    {"type": "italic", "children": ["Standalone italic"]},
    {"type": "underline", "children": ["Standalone underline"]},
    {
      "type": "list",
      "props": {"marker": "number"},
      "children": [
        {
          "type": "list-item",
          "children": [
            {"type": "bold", "children": ["The pitcher throws the ball."]}
          ]
        },
        {"type": "list-item", "children": ["The batter can swing or let it pass."]}
      ]
    }
  ]
}
```

# Render(39,10) @ 2bf75e2baabcda62031a39fb9447acc71bd08455b5786569f13783177850f366

```
Standalone bold

Standalone italic

Standalone underline

1. The pitcher throws the ball.
2. The batter can swing or let it pass.
```

## Styles

```
[
  {"at":[0,0],"text":"Standalone bold","modifiers":["BOLD"]},
  {"at":[0,2],"text":"Standalone italic","modifiers":["ITALIC"]},
  {"at":[0,4],"text":"Standalone underline","modifiers":["UNDERLINED"]},
  {"at":[0,6],"text":"1. The pitcher throws the ball.","modifiers":["BOLD"]},
  {"at":[0,7],"text":"2. ","modifiers":["BOLD"]}
]
```

# Render(26,12) narrow @ 790042d33d0beb2dc18310f6c0de243c0692b4c1fd64df5bdd8a329d9930bc38

```
Standalone bold

Standalone italic

Standalone underline

1. The pitcher throws the
   ball.
2. The batter can swing or
   let it pass.
```

## Styles

```
[
  {"at":[0,0],"text":"Standalone bold","modifiers":["BOLD"]},
  {"at":[0,2],"text":"Standalone italic","modifiers":["ITALIC"]},
  {"at":[0,4],"text":"Standalone underline","modifiers":["UNDERLINED"]},
  {"at":[0,6],"text":"1. The pitcher throws the","modifiers":["BOLD"]},
  {"at":[3,7],"text":"ball.","modifiers":["BOLD"]},
  {"at":[0,8],"text":"2. ","modifiers":["BOLD"]}
]
```

# Render(20,14) narrower @ 1724f90c9616efc2d6cb8cee9b6aa99d1a333adf072da98dd7f95d4005cf2b64

```
Standalone bold

Standalone italic

Standalone underline

1. The pitcher
   throws the ball.
2. The batter can
   swing or let it
   pass.
```

## Styles

```
[
  {"at":[0,0],"text":"Standalone bold","modifiers":["BOLD"]},
  {"at":[0,2],"text":"Standalone italic","modifiers":["ITALIC"]},
  {"at":[0,4],"text":"Standalone underline","modifiers":["UNDERLINED"]},
  {"at":[0,6],"text":"1. The pitcher","modifiers":["BOLD"]},
  {"at":[3,7],"text":"throws the ball.","modifiers":["BOLD"]},
  {"at":[0,8],"text":"2. ","modifiers":["BOLD"]}
]
```
