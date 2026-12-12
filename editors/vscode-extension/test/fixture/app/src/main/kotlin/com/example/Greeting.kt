package com.example

class Greeting(val name: String) {
    fun greet(): String = "Hello, $name"
}

fun main() {
    val greeting = Greeting("world")
    println(greeting.greet())
}
